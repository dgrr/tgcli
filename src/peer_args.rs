//! Lets peer flags (`--chat`, `--to`, `--user`, `--from`, `--ignore`) take an
//! `@username` or an exact chat name as well as a numeric ID.
//!
//! Clap parses these flags as `i64`, so names are swapped for IDs in argv
//! before parsing, using the local store. Marked IDs from the Bot API and
//! other clients (`-100…` for channels, `-…` for groups) become the bare
//! positive IDs the store uses. Positive IDs pass through as-is.

use crate::store::{PeerMatch, Store};
use anyhow::{bail, Result};
use std::ffi::OsString;

const PEER_FLAGS: &[&str] = &["--chat", "--to", "--user", "--from", "--ignore"];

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
        Some(crate::human_peer::EntityIdentity::from_stored_chat(&chat))
    } else {
        store
            .get_contact(id)
            .await?
            .map(|c| crate::human_peer::EntityIdentity::from_stored_contact(&c))
    };
    match entity {
        Some(entity) if entity.matches_name(label) => Ok(Some(id)),
        Some(entity) => bail!(
            "chat name mismatch for {flag} (ID {id}): got {label:?}, actual chat is {}. Retry with {:?}.",
            entity.actual_label(),
            entity.retry_target()
        ),
        None => Ok(None),
    }
}

/// Replace names and marked IDs in peer flags with bare numeric IDs.
pub async fn resolve(mut args: Vec<OsString>) -> Result<Vec<OsString>> {
    let slots = find_slots(&args);
    let mut store = None;
    for slot in slots {
        let id = match &slot.value {
            Value::Bare(id) => *id,
            Value::Name(name) => {
                let opened = match store.take() {
                    Some(s) => s,
                    None => Store::open(&crate::expand_home(&store_from_args(&args))).await?,
                };
                let matches = opened.find_peers(name).await?;
                let picked = if matches.is_empty() {
                    match resolve_named_id(slot.flag, &opened, name).await? {
                        Some(id) => Ok(id),
                        None => pick(slot.flag, name, matches),
                    }
                } else {
                    pick(slot.flag, name, matches)
                };
                store = Some(opened);
                picked?
            }
        };
        args[slot.index] = if slot.inline {
            format!("{}={id}", slot.flag).into()
        } else {
            id.to_string().into()
        };
    }
    Ok(args)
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
        ]))
        .await
        .unwrap_err();
        assert!(mismatch.to_string().contains("Alice Example"));
        Ok(())
    }
}
