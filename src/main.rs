mod app;
mod cmd;
mod error;
mod help;
mod out;
mod peer_args;
mod shutdown;
mod store;
mod tg;

use clap::{FromArgMatches, Parser};

#[derive(Parser, Debug, Clone)]
#[command(
    name = "tgcli",
    version,
    about = "Telegram CLI (pure Rust, no TDLib)",
    after_help = "Notes\n  \
                  --chat, --to, --user, --from and --ignore take an ID, @username or chat name.\n  \
                  TGCLI_STORE and TGCLI_OUTPUT set the defaults for --store and --output.\n  \
                  Agents: `tgcli skill show` prints a guide, `tgcli skill install` installs it."
)]
pub struct Cli {
    /// Store directory
    #[arg(long, global = true, env = "TGCLI_STORE", default_value = DEFAULT_STORE, hide_env = true)]
    pub store: String,

    /// text, json, markdown or none
    #[arg(
        long,
        global = true,
        value_enum,
        env = "TGCLI_OUTPUT",
        default_value = "text",
        hide_possible_values = true,
        hide_env = true
    )]
    pub output: out::OutputMode,

    /// Shorthand for --output json
    #[arg(long, global = true, conflicts_with = "output")]
    pub json: bool,

    #[command(subcommand)]
    pub command: cmd::Command,
}

pub const DEFAULT_STORE: &str = "~/.tgcli";

impl Cli {
    pub fn store_dir(&self) -> String {
        expand_home(&self.store)
    }
}

/// Expand a leading `~/` to the home directory.
pub fn expand_home(path: &str) -> String {
    match (path.strip_prefix("~/"), dirs::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest).to_string_lossy().into_owned(),
        _ => path.to_string(),
    }
}

/// Exit code for an error: 3 when the session is not authenticated, else 1.
fn exit_code(err: &anyhow::Error) -> i32 {
    if err.downcast_ref::<app::NotAuthenticated>().is_some() {
        3
    } else {
        1
    }
}

/// Agents run tgcli with stdout piped, so that is when JSON becomes the default.
fn stdout_is_terminal() -> bool {
    use std::io::IsTerminal;
    std::io::stdout().is_terminal()
}

/// Whether the output format was chosen by flag or env var (before parsing).
fn output_chosen(args: &[std::ffi::OsString]) -> bool {
    std::env::var_os("TGCLI_OUTPUT").is_some()
        || args
            .iter()
            .filter_map(|a| a.to_str())
            .any(|a| a == "--json" || a == "--output" || a.starts_with("--output="))
}

/// Whether errors should be JSON, decided before argv is parsed.
fn wants_json(args: &[std::ffi::OsString]) -> bool {
    let env_json = std::env::var("TGCLI_OUTPUT").is_ok_and(|v| v == "json");
    env_json
        || args
            .windows(2)
            .any(|w| w[0] == "--output" && w[1] == "json")
        || args.iter().any(|a| a == "--json" || a == "--output=json")
        || (!output_chosen(args) && !stdout_is_terminal())
}

/// Whether `--output` was given (flag or env) on this command or any subcommand.
fn output_set_explicitly(matches: &clap::ArgMatches) -> bool {
    use clap::parser::ValueSource;
    let here = matches!(
        matches.value_source("output"),
        Some(ValueSource::CommandLine | ValueSource::EnvVariable)
    );
    here || matches
        .subcommand()
        .is_some_and(|(_, sub)| output_set_explicitly(sub))
}

fn report_error(err: &anyhow::Error, json: bool) -> ! {
    let code = exit_code(err);
    if json {
        let body = serde_json::json!({ "error": format!("{err:#}"), "exit_code": code });
        eprintln!("{body}");
    } else {
        eprintln!("Error: {err:#}");
    }
    std::process::exit(code);
}

#[tokio::main]
async fn main() {
    env_logger::init();

    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let json_errors = wants_json(&args);
    let args = match peer_args::resolve(args).await {
        Ok(args) => args,
        Err(e) => report_error(&e, json_errors),
    };
    let matches = help::command().get_matches_from(args);
    let mut cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    // Agent mode: with stdout piped and no format chosen, print compact JSON.
    let agent_default = !stdout_is_terminal() && !output_set_explicitly(&matches);
    if cli.json || agent_default {
        cli.json = true;
        cli.output = out::OutputMode::Json;
    }
    out::set_pretty_json(stdout_is_terminal());

    // Set up global shutdown handler
    let shutdown = shutdown::ShutdownController::new();
    shutdown::set_global(shutdown.clone());

    // Spawn signal handler task
    let shutdown_clone = shutdown.clone();
    tokio::spawn(async move {
        if let Ok(()) = tokio::signal::ctrl_c().await {
            log::info!("Received Ctrl+C, initiating graceful shutdown...");
            shutdown_clone.trigger();
        }
    });

    let json_output = cli.output.is_json();
    if let Err(e) = cmd::run(cli).await {
        // Don't report error if we're shutting down gracefully
        if shutdown.is_triggered() {
            std::process::exit(0);
        }
        report_error(&e, json_output);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn explicit(args: &[&str]) -> bool {
        let matches = help::command().get_matches_from(args);
        output_set_explicitly(&matches)
    }

    #[test]
    fn detects_a_chosen_output_format() {
        std::env::remove_var("TGCLI_OUTPUT");
        assert!(!explicit(&["tgcli", "auth", "status"]));
        assert!(explicit(&["tgcli", "--output", "text", "auth", "status"]));
        assert!(explicit(&["tgcli", "auth", "status", "--output=markdown"]));
        assert!(explicit(&["tgcli", "sync", "--output", "text"]));
    }
}
