//! Grouped command lists in `-h`, for the root and for the long subcommand pages.
//!
//! clap cannot group subcommands (`help_heading` only applies to arguments), so
//! the listing is rendered here and the help template leaves out clap's own
//! `{subcommands}` block. Only the grouping lives here: every description is
//! read from the clap model, so help text is never written twice. Subcommands
//! stay visible in the model so `clap_complete` still completes them.

use crate::Cli;
use clap::{Command, CommandFactory};

/// A page's groups: a title and its subcommands, in display order.
type Groups = &'static [(&'static str, &'static [&'static str])];

/// Every visible subcommand must appear exactly once; the tests enforce it.
const ROOT: Groups = &[
    (
        "Messages",
        &[
            "send", "messages", "read", "typing", "polls", "drafts", "export",
        ],
    ),
    (
        "Chats & people",
        &[
            "chats", "topics", "folders", "contacts", "users", "stickers",
        ],
    ),
    ("Sync", &["sync", "daemon", "daemon-service"]),
    ("Account", &["auth", "profile"]),
    ("Local data", &["clear", "wipe"]),
    ("Setup", &["skill", "mcp", "completions", "version"]),
];

const CHATS: Groups = &[
    ("Browse", &["list", "show", "search", "members"]),
    (
        "Organize",
        &[
            "archive",
            "unarchive",
            "pin",
            "unpin",
            "mute",
            "unmute",
            "delete",
        ],
    ),
    (
        "Membership",
        &["create", "join", "leave", "add", "invite-link"],
    ),
    ("Moderation", &["ban", "kick", "unban", "promote", "demote"]),
];

const MESSAGES: Groups = &[
    (
        "Read",
        &[
            "list", "search", "show", "context", "fetch", "export", "download", "latest",
        ],
    ),
    (
        "Change",
        &["edit", "forward", "react", "pin", "unpin", "delete"],
    ),
    ("Bots", &["buttons", "click"]),
];

/// Grouped pages: the command path (empty = root) and its groups.
const PAGES: &[(&[&str], Groups)] = &[(&[], ROOT), (&["chats"], CHATS), (&["messages"], MESSAGES)];

/// The CLI with grouped listings on every page in [`PAGES`].
pub fn command() -> Command {
    let mut cmd = Cli::command();
    for (path, groups) in PAGES {
        cmd = at(cmd, path, &|target| group(target, path, groups));
    }
    cmd
}

/// Apply `f` to the command at `path`.
fn at(cmd: Command, path: &[&str], f: &dyn Fn(Command) -> Command) -> Command {
    match path.split_first() {
        None => f(cmd),
        Some((head, rest)) => cmd.mut_subcommand(head, |sub| at(sub, rest, f)),
    }
}

fn group(cmd: Command, path: &[&str], groups: Groups) -> Command {
    let listing = render(&cmd, groups);
    let after = match cmd.get_after_help() {
        Some(extra) => format!("{listing}\n\n{extra}"),
        None => listing,
    };
    let template = template(path);
    cmd.help_template(template).after_help(after)
}

/// `{subcommands}` is left out: the grouped listing comes in through
/// `{after-help}`, placed above `{options}`.
fn template(path: &[&str]) -> String {
    let prefix = if path.is_empty() {
        String::new()
    } else {
        format!("{} ", path.join(" "))
    };
    format!(
        "{{about-with-newline}}\n\
         {{usage-heading}} {{usage}}{{after-help}}\n\
         \n\
         Options:\n\
         {{options}}\n\
         \n\
         Run `tgcli {prefix}<command> --help` for one command's options."
    )
}

/// One page's listing, with descriptions from the clap model.
fn render(cmd: &Command, groups: Groups) -> String {
    let width = groups
        .iter()
        .flat_map(|(_, names)| names.iter())
        .map(|n| n.len())
        .max()
        .unwrap_or(0);
    let mut blocks = Vec::new();
    for (title, names) in groups {
        let mut block = String::from(*title);
        for name in *names {
            // A missing name is caught by `every_grouped_name_is_a_command`.
            let about = cmd
                .find_subcommand(name)
                .and_then(|s| s.get_about())
                .map(|a| a.to_string())
                .unwrap_or_default();
            block.push_str(&format!("\n  {name:width$}  {about}"));
        }
        blocks.push(block);
    }
    blocks.join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn page<'a>(cmd: &'a Command, path: &[&str]) -> &'a Command {
        path.iter().fold(cmd, |parent, name| {
            parent
                .find_subcommand(name)
                .unwrap_or_else(|| panic!("`tgcli {}` is not a command", path.join(" ")))
        })
    }

    fn names(groups: Groups) -> impl Iterator<Item = &'static str> {
        groups.iter().flat_map(|(_, n)| n.iter().copied())
    }

    #[test]
    fn every_command_is_grouped() {
        let cmd = Cli::command();
        for (path, groups) in PAGES {
            let grouped: HashSet<&str> = names(groups).collect();
            let missing: Vec<&str> = page(&cmd, path)
                .get_subcommands()
                .filter(|s| !s.is_hide_set() && s.get_name() != "help")
                .map(|s| s.get_name())
                .filter(|n| !grouped.contains(n))
                .collect();
            assert!(
                missing.is_empty(),
                "not in any `tgcli {} -h` group: {missing:?}",
                path.join(" ")
            );
        }
    }

    #[test]
    fn every_grouped_name_is_a_command() {
        let cmd = Cli::command();
        for (path, groups) in PAGES {
            let target = page(&cmd, path);
            let dangling: Vec<&str> = names(groups)
                .filter(|n| target.find_subcommand(n).is_none())
                .collect();
            assert!(dangling.is_empty(), "not a subcommand: {dangling:?}");
        }
    }

    #[test]
    fn no_command_is_grouped_twice() {
        for (_, groups) in PAGES {
            let mut seen = HashSet::new();
            let dupes: Vec<&str> = names(groups).filter(|n| !seen.insert(*n)).collect();
            assert!(dupes.is_empty(), "grouped twice: {dupes:?}");
        }
    }

    #[test]
    fn grouped_pages_fit_eighty_columns() {
        for (path, _) in PAGES {
            let mut cmd = command().term_width(100);
            cmd.build();
            let help = page(&cmd, path).clone().render_help().to_string();
            let long: Vec<&str> = help.lines().filter(|l| l.chars().count() > 80).collect();
            assert!(
                long.is_empty(),
                "`tgcli {} -h` lines over 80 columns: {long:#?}",
                path.join(" ")
            );
        }
    }
}
