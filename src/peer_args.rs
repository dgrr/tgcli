//! Lets peer flags (`--chat`, `--to`, `--user`, `--from`, `--ignore`) take an
//! `@username` or an exact chat name as well as a numeric ID.
//!
//! Clap parses these flags as `i64`, so names are swapped for IDs in argv
//! before parsing, using the local store. Numeric values pass through as-is.

use crate::store::{PeerMatch, Store};
use anyhow::{bail, Result};
use std::ffi::OsString;

const PEER_FLAGS: &[&str] = &["--chat", "--to", "--user", "--from", "--ignore"];

/// Where a peer value sits in argv.
struct Slot {
    index: usize,
    flag: &'static str,
    value: String,
    /// True for the `--flag=value` form.
    inline: bool,
}

fn needs_lookup(value: &str) -> bool {
    !value.is_empty() && value.parse::<i64>().is_err()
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
                if let Some(value) = args.get(i + 1).and_then(|v| v.to_str()) {
                    if needs_lookup(value) && !value.starts_with("--") {
                        slots.push(Slot {
                            index: i + 1,
                            flag,
                            value: value.to_string(),
                            inline: false,
                        });
                    }
                }
                i += 1;
                break;
            }
            if let Some(value) = arg.strip_prefix(flag).and_then(|r| r.strip_prefix('=')) {
                if needs_lookup(value) {
                    slots.push(Slot {
                        index: i,
                        flag,
                        value: value.to_string(),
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
             Run `tgcli sync`, or find the ID with `tgcli chats list --query <text> --json`."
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

/// Replace names in peer flags with their numeric IDs.
pub async fn resolve(mut args: Vec<OsString>) -> Result<Vec<OsString>> {
    let slots = find_slots(&args);
    if slots.is_empty() {
        return Ok(args);
    }
    let store_dir = crate::expand_home(&store_from_args(&args));
    let store = Store::open(&store_dir).await?;
    for slot in slots {
        let id = pick(slot.flag, &slot.value, store.find_peers(&slot.value).await?)?;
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
    fn finds_only_non_numeric_peer_values() {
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
        ]);
        let slots = find_slots(&args);
        let got: Vec<(usize, &str, bool)> = slots
            .iter()
            .map(|s| (s.index, s.value.as_str(), s.inline))
            .collect();
        assert_eq!(got, vec![(3, "@alice", false), (6, "Team", true)]);
    }

    #[test]
    fn stops_at_double_dash() {
        let args = argv(&["tgcli", "send", "--", "--to", "@alice"]);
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
}
