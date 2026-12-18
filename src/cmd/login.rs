//! Login in separate steps, one process each, so agents and scripts can log in:
//!
//! 1. `tgcli auth start --phone <PHONE>` asks Telegram to send a login code.
//! 2. `tgcli auth code <CODE>` signs in, or reports that a 2FA password is needed.
//! 3. `tgcli auth password` (password on stdin) finishes a 2FA login.
//!
//! The half-finished login lives in `<store>/login.json` (mode 600). The MTProto
//! auth key and home DC are already persisted by the session, so later steps
//! talk to Telegram with the same key that requested the code.

use crate::app::App;
use crate::out;
use crate::tg;
use crate::Cli;
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use grammers_client::peer::User;
use grammers_client::SignInError;
use grammers_mtsender::InvocationError;
use grammers_session::types::{PeerInfo, UpdateState, UpdatesState};
use grammers_session::Session;
use grammers_tl_types as tl;
use serde::{Deserialize, Serialize};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

const STATE_FILE: &str = "login.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Stage {
    /// Code requested; waiting for `auth code`.
    Code,
    /// Code accepted; waiting for `auth password`.
    Password,
}

/// A login in progress, saved between steps.
#[derive(Debug, Serialize, Deserialize)]
struct LoginState {
    stage: Stage,
    phone: String,
    phone_code_hash: String,
    started_at: DateTime<Utc>,
}

fn state_path(store_dir: &str) -> PathBuf {
    Path::new(store_dir).join(STATE_FILE)
}

fn load_state(store_dir: &str) -> Result<LoginState> {
    let path = state_path(store_dir);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            bail!("No login in progress. Start one with `tgcli auth start --phone <PHONE>`.")
        }
        Err(e) => return Err(e).with_context(|| format!("Failed to read {}", path.display())),
    };
    serde_json::from_str(&text).with_context(|| {
        format!(
            "{} is damaged. Start again with `tgcli auth start`.",
            path.display()
        )
    })
}

fn save_state(store_dir: &str, state: &LoginState) -> Result<()> {
    let path = state_path(store_dir);
    let body = serde_json::to_string_pretty(state)?;
    write_private(&path, body.as_bytes())
        .with_context(|| format!("Failed to write {}", path.display()))
}

#[cfg(unix)]
fn write_private(path: &Path, body: &[u8]) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(body)
}

#[cfg(not(unix))]
fn write_private(path: &Path, body: &[u8]) -> io::Result<()> {
    std::fs::write(path, body)
}

fn clear_state(store_dir: &str) {
    let _ = std::fs::remove_file(state_path(store_dir));
}

/// Print a step result: JSON with `--json`, else the human message.
fn report(cli: &Cli, json: serde_json::Value, human: &str) -> Result<()> {
    if cli.output.is_json() {
        out::write_json(&json)
    } else if !cli.output.is_none() {
        println!("{human}");
        Ok(())
    } else {
        Ok(())
    }
}

async fn fail_if_logged_in(app: &App) -> Result<()> {
    if app.tg.client.is_authorized().await? {
        bail!("Already logged in. Run `tgcli auth logout` first to switch accounts.");
    }
    Ok(())
}

/// Step 1: ask Telegram to send a login code to `phone`.
pub async fn start(cli: &Cli, phone: &str) -> Result<()> {
    let phone = phone.trim();
    if phone.is_empty() {
        bail!("--phone is empty");
    }
    let store_dir = cli.store_dir();
    let app = App::new_unauthed(cli).await?;
    fail_if_logged_in(&app).await?;

    let creds = tg::ApiCredentials::from_env()?;
    let request = tl::functions::auth::SendCode {
        phone_number: phone.to_string(),
        api_id: creds.id,
        api_hash: creds.hash,
        settings: tl::types::CodeSettings {
            allow_flashcall: false,
            current_number: false,
            allow_app_hash: false,
            allow_missed_call: false,
            allow_firebase: false,
            logout_tokens: None,
            token: None,
            app_sandbox: None,
            unknown_number: false,
        }
        .into(),
    };

    let client = &app.tg.client;
    let sent = match client.invoke(&request).await {
        Err(InvocationError::Rpc(err)) if err.code == 303 => {
            // The account lives on another datacenter: make it the home DC
            // (persisted in the session) and ask again there.
            let dc = err
                .value
                .context("Telegram asked to switch datacenter without saying which")?;
            let dc = i32::try_from(dc).context("datacenter id out of range")?;
            app.tg.session.set_home_dc_id(dc).await?;
            client.invoke(&request).await
        }
        other => other,
    }
    .with_context(|| format!("Failed to request a login code for {phone}"))?;

    let phone_code_hash = match sent {
        tl::enums::auth::SentCode::Code(code) => code.phone_code_hash,
        tl::enums::auth::SentCode::Success(_) => {
            bail!("Telegram logged in without a code; run `tgcli auth status`.")
        }
        tl::enums::auth::SentCode::PaymentRequired(_) => {
            bail!("Telegram requires a payment to send a login code to this number.")
        }
    };

    save_state(
        &store_dir,
        &LoginState {
            stage: Stage::Code,
            phone: phone.to_string(),
            phone_code_hash,
            started_at: Utc::now(),
        },
    )?;

    report(
        cli,
        serde_json::json!({
            "status": "code_sent",
            "phone": phone,
            "next": "tgcli auth code <CODE>",
        }),
        "Login code sent via Telegram. Next: tgcli auth code <CODE>",
    )
}

/// Step 2: sign in with the code from Telegram.
pub async fn code(cli: &Cli, code: &str) -> Result<()> {
    let code: String = code.chars().filter(|c| !c.is_whitespace()).collect();
    if code.is_empty() {
        bail!("The login code is empty");
    }
    let store_dir = cli.store_dir();
    let mut state = load_state(&store_dir)?;
    if state.stage == Stage::Password {
        bail!(
            "The code was already accepted. Finish with `tgcli auth password` (password on stdin)."
        );
    }

    let app = App::new_unauthed(cli).await?;
    let request = tl::functions::auth::SignIn {
        phone_number: state.phone.clone(),
        phone_code_hash: state.phone_code_hash.clone(),
        phone_code: Some(code),
        email_verification: None,
    };

    match app.tg.client.invoke(&request).await {
        Ok(tl::enums::auth::Authorization::Authorization(auth)) => {
            let user = complete_login(&app, auth).await?;
            clear_state(&store_dir);
            logged_in(cli, &user)
        }
        Ok(tl::enums::auth::Authorization::SignUpRequired(_)) => {
            clear_state(&store_dir);
            bail!("This phone number has no Telegram account. Sign up in a Telegram app first.")
        }
        Err(err) if err.is("SESSION_PASSWORD_NEEDED") => {
            state.stage = Stage::Password;
            save_state(&store_dir, &state)?;
            let hint = password_hint(&app).await.unwrap_or_default();
            let human = if hint.is_empty() {
                "Two-factor password required. Next: tgcli auth password (password on stdin)"
                    .to_string()
            } else {
                format!(
                    "Two-factor password required (hint: {hint}). \
                     Next: tgcli auth password (password on stdin)"
                )
            };
            report(
                cli,
                serde_json::json!({
                    "status": "password_required",
                    "hint": hint,
                    "next": "tgcli auth password",
                }),
                &human,
            )
        }
        Err(err) if err.is("PHONE_CODE_EXPIRED") => {
            clear_state(&store_dir);
            bail!("The login code expired. Start again with `tgcli auth start --phone <PHONE>`.")
        }
        Err(err) if err.is("PHONE_CODE_*") => {
            bail!("Wrong login code. Try `tgcli auth code <CODE>` again.")
        }
        Err(err) => Err(err).context("Sign in failed"),
    }
}

/// Step 3: finish a 2FA login. The password comes from stdin.
pub async fn password(cli: &Cli) -> Result<()> {
    let store_dir = cli.store_dir();
    let state = load_state(&store_dir)?;
    if state.stage != Stage::Password {
        bail!("No password needed yet. Send the login code first with `tgcli auth code <CODE>`.");
    }
    let password = read_password()?;

    let app = App::new_unauthed(cli).await?;
    let token = grammers_client::client::PasswordToken::new(
        match app
            .tg
            .client
            .invoke(&tl::functions::account::GetPassword {})
            .await
            .context("Failed to fetch 2FA parameters")?
        {
            tl::enums::account::Password::Password(p) => p,
        },
    );
    match app
        .tg
        .client
        .check_password(token, password.as_bytes())
        .await
    {
        Ok(user) => {
            clear_state(&store_dir);
            logged_in(cli, &user)
        }
        Err(SignInError::InvalidPassword(_)) => {
            bail!("Wrong 2FA password. Try `tgcli auth password` again.")
        }
        Err(e) => Err(anyhow::anyhow!("2FA login failed: {e}")),
    }
}

/// Password from stdin: a hidden prompt on a terminal, else the first line of a pipe.
fn read_password() -> Result<String> {
    use std::io::IsTerminal;
    let password = if io::stdin().is_terminal() {
        rpassword::prompt_password("2FA password: ")?
    } else {
        let mut text = String::new();
        io::stdin().read_to_string(&mut text)?;
        text.lines().next().unwrap_or_default().to_string()
    };
    if password.is_empty() {
        bail!("No password on stdin. Pipe it in, e.g. `printf '%s\\n' \"$PW\" | tgcli auth password`.");
    }
    Ok(password)
}

async fn password_hint(app: &App) -> Option<String> {
    match app
        .tg
        .client
        .invoke(&tl::functions::account::GetPassword {})
        .await
        .ok()?
    {
        tl::enums::account::Password::Password(p) => p.hint,
    }
}

/// What grammers' private `complete_login` does after a raw `auth.signIn`:
/// remember the logged-in user and the current update state in the session.
async fn complete_login(app: &App, auth: tl::types::auth::Authorization) -> Result<User> {
    let client = &app.tg.client;
    let update_state = client
        .invoke(&tl::functions::updates::GetState {})
        .await
        .ok();
    let user = User::from_raw(client, auth.user);
    let auth = user
        .to_ref()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to read the logged-in user: {e}"))?
        .map(|r| r.auth);
    let session = &app.tg.session;
    session
        .cache_peer(PeerInfo::User {
            id: user.id().bare_id_unchecked(),
            auth,
            bot: Some(user.is_bot()),
            is_self: Some(true),
        })
        .await?;
    if let Some(tl::enums::updates::State::State(state)) = update_state {
        session
            .set_update_state(UpdateState::All(UpdatesState {
                pts: state.pts,
                qts: state.qts,
                date: state.date,
                seq: state.seq,
                channels: Vec::new(),
            }))
            .await?;
    }
    Ok(user)
}

fn logged_in(cli: &Cli, user: &User) -> Result<()> {
    let name = user.first_name().unwrap_or_default().to_string();
    report(
        cli,
        serde_json::json!({
            "status": "logged_in",
            "authenticated": true,
            "user": name,
            "id": user.id().bare_id_unchecked(),
        }),
        &format!("Logged in as {name}. Next: tgcli sync"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_round_trips_with_private_mode() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = dir.path().to_string_lossy().to_string();
        assert!(load_state(&store).is_err());

        let state = LoginState {
            stage: Stage::Password,
            phone: "+10000000000".into(),
            phone_code_hash: "abc".into(),
            started_at: Utc::now(),
        };
        save_state(&store, &state)?;
        let loaded = load_state(&store)?;
        assert_eq!(loaded.stage, Stage::Password);
        assert_eq!(loaded.phone_code_hash, "abc");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(state_path(&store))?.permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        clear_state(&store);
        assert!(load_state(&store).is_err());
        Ok(())
    }
}
