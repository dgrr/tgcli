//! Lets peer flags (`--chat`, `--to`, `--user`, `--from`, `--ignore`) take an
//! `@username` or an exact chat name as well as a numeric ID.
//!
//! Clap parses these flags as `i64`, so names are swapped for IDs in argv
//! before parsing. Names come from the local store, or from Telegram for cloud
//! reads, so those need no sync and never act on a stale username. Commands
//! that change something always use the local store. Marked IDs from the Bot API and
//! other clients (`-100…` for channels, `-…` for groups) become the bare
//! positive IDs the store uses. Positive IDs pass through as-is.

use crate::app::App;
use crate::cloud::telegram::Telegram;
use crate::human_peer::EntityIdentity;
use crate::store::{PeerMatch, Store};
use anyhow::{bail, Context, Result};
use std::ffi::OsString;

const PEER_FLAGS: &[&str] = &["--chat", "--to", "--user", "--from", "--ignore"];

/// Set by the MCP server for reads that go to Telegram without a `--source`
/// option, such as `messages latest`.
pub const LIVE_NAMES_ENV: &str = "TGCLI_LIVE_NAMES";

/// Where a peer value sits in argv.
struct Slot {
    index: usize,
    flag: &'static str,
    value: Value,
    /// True for the `--flag=value` form.
    inline: bool,
}

enum Value {
    /// A name or `@username` to look up.
    Name(String),
    /// A marked ID, already turned into its bare form.
    Bare(i64),
}

/// Offset Telegram clients add to channel IDs to mark them (`-100…`).
const CHANNEL_MARK: i64 = 1_000_000_000_000;

/// Turn a marked ID into a bare ID: `-1001234567890` to `1234567890`, `-42` to `42`.
pub(crate) fn bare_id(marked: i64) -> i64 {
    if marked <= -CHANNEL_MARK {
        -(marked + CHANNEL_MARK)
    } else {
        marked.saturating_neg()
    }
}

fn classify(flag: &str, value: &str) -> Option<Value> {
    if flag == "--from" && value.eq_ignore_ascii_case("me") {
        return None;
    }
    match value.parse::<i64>() {
        Ok(n) if n < 0 => Some(Value::Bare(bare_id(n))),
        Ok(_) => None,
        Err(_) if value.is_empty() || value.starts_with("--") => None,
        Err(_) => Some(Value::Name(value.to_string())),
    }
}

fn find_slots(args: &[OsString]) -> Vec<Slot> {
    let mut slots = Vec::new();
    let mut i = 1;
    while i < args.len() {
        let Some(arg) = args[i].to_str() else {
            i += 1;
            continue;
        };
        if arg == "--" {
            break;
        }
        for flag in PEER_FLAGS {
            if arg == *flag {
                if let Some(value) = args
                    .get(i + 1)
                    .and_then(|v| v.to_str())
                    .and_then(|v| classify(flag, v))
                {
                    slots.push(Slot {
                        index: i + 1,
                        flag,
                        value,
                        inline: false,
                    });
                }
                i += 1;
                break;
            }
            if let Some(value) = arg.strip_prefix(flag).and_then(|r| r.strip_prefix('=')) {
                if let Some(value) = classify(flag, value) {
                    slots.push(Slot {
                        index: i,
                        flag,
                        value,
                        inline: true,
                    });
                }
                break;
            }
        }
        i += 1;
    }
    slots
}

/// Value of `--store` from argv, then `TGCLI_STORE`, then the default.
fn store_from_args(args: &[OsString]) -> String {
    let mut iter = args.iter().filter_map(|a| a.to_str());
    while let Some(arg) = iter.next() {
        if arg == "--store" {
            if let Some(v) = iter.next() {
                return v.to_string();
            }
        } else if let Some(v) = arg.strip_prefix("--store=") {
            return v.to_string();
        }
    }
    std::env::var("TGCLI_STORE").unwrap_or_else(|_| crate::DEFAULT_STORE.to_string())
}

fn pick(flag: &str, value: &str, matches: Vec<PeerMatch>) -> Result<i64> {
    match matches.as_slice() {
        [one] => Ok(one.id),
        [] => bail!(
            "{flag} {value:?}: no chat or contact with that username or name in the local store. \
             Run `tgcli sync`, or find the ID with `tgcli chats list --query <text>`."
        ),
        many => {
            let list: Vec<String> = many
                .iter()
                .map(|m| {
                    let user = m
                        .username
                        .as_deref()
                        .map(|u| format!(" @{u}"))
                        .unwrap_or_default();
                    format!("  {} ({}) {}{}", m.id, m.kind, m.name, user)
                })
                .collect();
            bail!(
                "{flag} {value:?} matches several chats; pass the numeric ID:\n{}",
                list.join("\n")
            )
        }
    }
}

/// Fallback for read flags when an agent passes `"<name> (<id>)"` and no chat
/// is literally named `"<name> (<id>)"`.
async fn resolve_named_id(flag: &str, store: &Store, raw: &str) -> Result<Option<i64>> {
    let Some((label, id)) = crate::human_peer::split_named_id(raw) else {
        return Ok(None);
    };
    let entity = if let Some(chat) = store.get_chat(id).await? {
        Some(EntityIdentity::from_stored_chat(&chat))
    } else {
        store
            .get_contact(id)
            .await?
            .map(|c| EntityIdentity::from_stored_contact(&c))
    };
    entity
        .map(|entity| check_label(flag, label, id, &entity))
        .transpose()
}

/// The ID from `"<name> (<id>)"`, if the name fits the chat with that ID.
fn check_label(flag: &str, label: &str, id: i64, entity: &EntityIdentity) -> Result<i64> {
    if entity.matches_name(label) {
        return Ok(id);
    }
    bail!(
        "chat name mismatch for {flag} (ID {id}): got {label:?}, actual chat is {}. Retry with {:?}.",
        entity.actual_label(),
        entity.retry_target()
    )
}

/// Whether argv is a cloud read, before clap has parsed it: a command with a
/// `--source` option that does not ask for `local`.
fn is_cloud_read(args: &[OsString]) -> bool {
    let words: Vec<&str> = args
        .iter()
        .skip(1)
        .map(|a| a.to_str().unwrap_or(""))
        .take_while(|a| *a != "--")
        .collect();
    let root = crate::help::command();
    let mut command = &root;
    let mut is_value = false;
    for word in &words {
        if !is_value {
            command = command.find_subcommand(word).unwrap_or(command);
        }
        // Global options that take a value can come before the command.
        is_value = ["--store", "--output"].contains(word);
    }
    command.get_arguments().any(|a| a.get_id() == "source")
        && !words.contains(&"--source=local")
        && !words.windows(2).any(|w| w == ["--source", "local"])
}

/// Open chats and contacts whose username or full name equals `name`, by the
/// same rules as [`Store::find_peers`].
fn live_matches(name: &str, peers: &[(PeerMatch, EntityIdentity)]) -> Vec<PeerMatch> {
    let needle = name.trim().to_lowercase();
    let mut found: Vec<PeerMatch> = Vec::new();
    for (peer, _) in peers {
        let by_username = peer
            .username
            .as_deref()
            .is_some_and(|u| u.to_lowercase() == needle);
        if (by_username || peer.name.trim().to_lowercase() == needle)
            && !found.iter().any(|f| f.id == peer.id && f.kind == peer.kind)
        {
            found.push(peer.clone());
        }
    }
    found
}

/// Look a name up on Telegram.
pub(crate) async fn resolve_live<T: Telegram>(
    tg: &T,
    store: &Store,
    flag: &str,
    name: &str,
) -> Result<i64> {
    if let Some(username) = name.trim().strip_prefix('@') {
        // Never fall back to the store here: the username may have moved.
        return tg
            .username(username)
            .await?
            .with_context(|| format!("{flag} {name:?}: no one on Telegram has that username"));
    }
    let mut peers: Vec<(PeerMatch, EntityIdentity)> = Vec::new();
    for c in tg.dialogs().await? {
        let identity = EntityIdentity::from_stored_chat(&c.chat);
        let peer = PeerMatch {
            id: c.chat.id,
            kind: c.chat.kind,
            name: c.chat.name,
            username: c.chat.username,
        };
        peers.push((peer, identity));
    }
    for c in tg.contacts().await? {
        let identity = EntityIdentity::from_stored_contact(&c);
        let peer = PeerMatch {
            id: c.user_id,
            kind: "user".to_string(),
            name: c.name,
            username: c.username,
        };
        peers.push((peer, identity));
    }
    let matches = live_matches(name, &peers);
    if !matches.is_empty() {
        return pick(flag, name, matches);
    }
    if let Some((label, id)) = crate::human_peer::split_named_id(name) {
        if let Some((_, identity)) = peers.iter().find(|(p, _)| p.id == id) {
            return check_label(flag, label, id, identity);
        }
    }
    // People who only share a group with this account are in neither list.
    // Their IDs do not change, so a synced name still helps, but say so.
    let id = match resolve_named_id(flag, store, name).await? {
        Some(id) => id,
        None => {
            let known = store.find_peers(name).await?;
            if known.is_empty() {
                bail!(
                    "{flag} {name:?}: no chat or contact on Telegram has that name. \
                     Pass an @username or a numeric ID."
                );
            }
            pick(flag, name, known)?
        }
    };
    eprintln!(
        "Note: {flag} {name:?} is not in your Telegram chats or contacts; \
         used ID {id} from the local database."
    );
    Ok(id)
}

/// Replace names and marked IDs in peer flags with bare numeric IDs.
pub async fn resolve(mut args: Vec<OsString>) -> Result<Vec<OsString>> {
    let slots = find_slots(&args);
    if slots.is_empty() {
        return Ok(args);
    }
    let has_names = slots.iter().any(|s| matches!(s.value, Value::Name(_)));
    if !has_names {
        for slot in &slots {
            if let Value::Bare(id) = slot.value {
                replace(&mut args, slot, id);
            }
        }
        return Ok(args);
    }

    let store_dir = crate::expand_home(&store_from_args(&args));
    let live = std::env::var_os(LIVE_NAMES_ENV).is_some() || is_cloud_read(&args);
    let app = if live {
        Some(
            App::open(&store_dir)
                .await
                .context("Could not look up a chat name on Telegram")?,
        )
    } else {
        None
    };
    let store = Store::open(&store_dir).await?;
    let mut result = Ok(());
    for slot in &slots {
        let id = match &slot.value {
            Value::Bare(id) => Ok(*id),
            Value::Name(name) => match &app {
                Some(app) => resolve_live(app, &store, slot.flag, name).await,
                None => resolve_local(&store, slot.flag, name).await,
            },
        };
        match id {
            Ok(id) => replace(&mut args, slot, id),
            Err(e) => {
                result = Err(e);
                break;
            }
        }
    }
    // The command opens its own connection on the same session.
    if let Some(app) = app {
        app.tg.close().await;
    }
    result.map(|()| args)
}

async fn resolve_local(store: &Store, flag: &str, name: &str) -> Result<i64> {
    let matches = store.find_peers(name).await?;
    if matches.is_empty() {
        if let Some(id) = resolve_named_id(flag, store, name).await? {
            return Ok(id);
        }
    }
    pick(flag, name, matches)
}

fn replace(args: &mut [OsString], slot: &Slot, id: i64) {
    args[slot.index] = if slot.inline {
        format!("{}={id}", slot.flag).into()
    } else {
        id.to_string().into()
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn finds_names_and_marked_ids() {
        let args = argv(&[
            "tgcli",
            "send",
            "--to",
            "@alice",
            "--message",
            "@bob",
            "--chat=Team",
            "--user",
            "42",
            "--from",
            "-1001234567890",
            "--ignore=-42",
        ]);
        let got: Vec<(usize, String, bool)> = find_slots(&args)
            .into_iter()
            .map(|s| {
                let v = match s.value {
                    Value::Name(n) => n,
                    Value::Bare(id) => id.to_string(),
                };
                (s.index, v, s.inline)
            })
            .collect();
        assert_eq!(
            got,
            vec![
                (3, "@alice".to_string(), false),
                (6, "Team".to_string(), true),
                (10, "1234567890".to_string(), false),
                (11, "42".to_string(), true),
            ]
        );
    }

    #[test]
    fn stops_at_double_dash() {
        let args = argv(&["tgcli", "send", "--", "--to", "@alice"]);
        assert!(find_slots(&args).is_empty());
    }

    #[test]
    fn keeps_from_me_literal() {
        let args = argv(&["tgcli", "messages", "search", "--from", "me", "--from=ME"]);
        assert!(find_slots(&args).is_empty());
    }

    #[test]
    fn cloud_reads_are_seen_before_parsing() {
        for args in [
            &["tgcli", "messages", "list"][..],
            &["tgcli", "--store", "send", "messages", "list"],
            &["tgcli", "messages", "list", "--source", "cloud"],
            &["tgcli", "messages", "search", "--", "--source=local"],
            &["tgcli", "export", "--chat", "Team"],
        ] {
            assert!(is_cloud_read(&argv(args)), "{args:?}");
        }
        for args in [
            &["tgcli", "messages", "list", "--source", "local"][..],
            &["tgcli", "--json", "chats", "show", "--source=local"],
            &["tgcli", "messages", "delete", "--chat", "Team"],
            &["tgcli", "send", "--to", "Alice", "--message", "export"],
        ] {
            assert!(!is_cloud_read(&argv(args)), "{args:?}");
        }
    }

    #[tokio::test]
    async fn resolves_username_and_name() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().to_string_lossy().to_string();
        let store = Store::open(&path).await?;
        store
            .upsert_chat(10, "group", "Team Chat", None, None, false, None, false)
            .await?;
        store
            .upsert_chat(20, "user", "Alice", Some("alice"), None, false, None, false)
            .await?;
        drop(store);

        let out = resolve(argv(&[
            "tgcli",
            "--store",
            &path,
            "send",
            "--to",
            "@Alice",
            "--chat=team chat",
        ]))
        .await?;
        assert_eq!(out[5], OsString::from("20"));
        assert_eq!(out[6], OsString::from("--chat=10"));

        let err = resolve(argv(&[
            "tgcli", "--store", &path, "read", "--chat", "nobody",
        ]))
        .await
        .unwrap_err();
        assert!(err.to_string().contains("tgcli sync"));
        Ok(())
    }

    #[tokio::test]
    async fn resolves_named_id_without_shadowing_literal_parentheses_title() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().to_string_lossy().to_string();
        let store = Store::open(&path).await?;
        store
            .upsert_chat(500, "group", "Ops (2026)", None, None, false, None, false)
            .await?;
        store
            .upsert_chat(
                20,
                "user",
                "Alice Example",
                Some("alice_ex"),
                None,
                false,
                None,
                false,
            )
            .await?;
        drop(store);

        let out = resolve(argv(&[
            "tgcli",
            "--store",
            &path,
            "chats",
            "show",
            "--chat",
            "Ops (2026)",
            "--source=local",
        ]))
        .await?;
        assert_eq!(out[6], OsString::from("500"));

        let out2 = resolve(argv(&[
            "tgcli",
            "--store",
            &path,
            "chats",
            "show",
            "--chat",
            "Alice Example (20)",
            "--source=local",
        ]))
        .await?;
        assert_eq!(out2[6], OsString::from("20"));

        let mismatch = resolve(argv(&[
            "tgcli",
            "--store",
            &path,
            "chats",
            "show",
            "--chat",
            "Bob Sample (20)",
            "--source=local",
        ]))
        .await
        .unwrap_err();
        assert!(mismatch.to_string().contains("Alice Example"));
        Ok(())
    }
}
