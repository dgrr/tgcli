//! Human-readable peer targets (`"<name> (<id>)"`) for `tgcli-mcp --human`
//! and `tgcli mcp --human`.
//!
//! In human mode, write tools take peer targets as `"<name> (<id>)"` so
//! approval prompts show who is affected while keeping the numeric `<id>`
//! authoritative. Before executing the command, the worker resolves `<id>`
//! against Telegram and verifies that `<name>` matches the entity.

use crate::app::App;
use crate::store::Store;
use crate::Cli;
use anyhow::{Context, Result};
use grammers_client::peer::Peer;
use grammers_session::types::{PeerAuth, PeerId, PeerRef};
use grammers_session::Session;
use grammers_tl_types as tl;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;

/// Internal environment variable carrying JSON-encoded [`PeerCheck`] items
/// from the MCP server to the single-command worker child process.
pub const VERIFY_PEERS_ENV: &str = "TGCLI_MCP_VERIFY_PEERS";

/// One peer target extracted from an MCP write-tool call in `--human` mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerCheck {
    /// Schema parameter name (`to`, `chat`, `user`, `chat_id`, `include`).
    pub param: String,
    /// Authoritative bare positive Telegram peer ID.
    pub id: i64,
    /// Raw string passed by the caller.
    pub raw: String,
    /// Name portion before `(<id>)`. `None` when the caller passed a bare ID
    /// or omitted the name, which always fails verification after resolving
    /// `id` so the error can name the real chat.
    pub provided_name: Option<String>,
}

/// Validation failure for a peer target in `--human` mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HumanPeerError {
    InvalidFormat {
        param: String,
        got: String,
    },
    MissingNameResolved {
        param: String,
        id: i64,
        actual: String,
        retry: String,
    },
    MissingNameUnresolved {
        param: String,
        got: String,
    },
    NameMismatch {
        param: String,
        id: i64,
        provided: String,
        actual: String,
        retry: String,
    },
}

impl fmt::Display for HumanPeerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidFormat { param, got } => write!(
                f,
                "argument `{param}` requires \"<name> (<id>)\" in --human mode \
                 (for example \"Alice Example (100200300)\"), got {got:?}. \
                 Look up the exact name and numeric ID with chats_list or chats_show first."
            ),
            Self::MissingNameResolved {
                param,
                id,
                actual,
                retry,
            } => write!(
                f,
                "argument `{param}` requires \"<name> (<id>)\" in --human mode: \
                 ID {id} is {actual}. Retry with {retry:?}."
            ),
            Self::MissingNameUnresolved { param, got } => write!(
                f,
                "argument `{param}` requires \"<name> (<id>)\" in --human mode \
                 (for example \"Alice Example (100200300)\"), got {got:?}."
            ),
            Self::NameMismatch {
                param,
                id,
                provided,
                actual,
                retry,
            } => write!(
                f,
                "chat name mismatch for `{param}` (ID {id}): got {provided:?}, \
                 actual chat is {actual}. Retry with {retry:?}."
            ),
        }
    }
}

impl std::error::Error for HumanPeerError {}

/// Trim leading/trailing whitespace and collapse internal runs of whitespace to one ASCII space.
pub fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Normalize a chat title or user name for case-insensitive, whitespace-insensitive matching.
pub fn normalize_name(s: &str) -> String {
    collapse_whitespace(s).to_lowercase()
}

/// Build a user's display full name from `first_name` and `last_name`.
pub fn user_full_name(first_name: &str, last_name: &str) -> String {
    let first = collapse_whitespace(first_name);
    let last = collapse_whitespace(last_name);
    match (first.is_empty(), last.is_empty()) {
        (false, false) => format!("{first} {last}"),
        (false, true) => first,
        (true, false) => last,
        (true, true) => String::new(),
    }
}

/// Convert a positive or marked negative Telegram ID into a positive bare ID.
pub fn to_positive_bare_id(n: i64) -> Option<i64> {
    let bare = if n < 0 {
        crate::peer_args::bare_id(n)
    } else {
        n
    };
    (bare > 0).then_some(bare)
}

/// Parse a peer argument in `--human` mode into `(authoritative_bare_id, PeerCheck)`.
///
/// Accepts `"<name> (<id>)"` for subsequent server-side name verification.
/// Bare numeric IDs (`"12345"`) and empty names (`"(12345)"`) also return a
/// [`PeerCheck`] with `provided_name: None` so the worker resolves the ID and
/// includes the real chat name in its rejection error. Strings without a valid
/// numeric ID fail immediately.
pub fn parse_human_peer_arg(
    param: &str,
    raw: &str,
) -> std::result::Result<(i64, PeerCheck), HumanPeerError> {
    let trimmed = raw.trim();

    if let Ok(n) = trimmed.parse::<i64>() {
        let id = to_positive_bare_id(n).ok_or_else(|| HumanPeerError::InvalidFormat {
            param: param.to_string(),
            got: raw.to_string(),
        })?;
        return Ok((
            id,
            PeerCheck {
                param: param.to_string(),
                id,
                raw: raw.to_string(),
                provided_name: None,
            },
        ));
    }

    if let Some(without_close) = trimmed.strip_suffix(')') {
        if let Some((name_part, id_part)) = without_close.rsplit_once('(') {
            if let Ok(n) = id_part.trim().parse::<i64>() {
                let id = to_positive_bare_id(n).ok_or_else(|| HumanPeerError::InvalidFormat {
                    param: param.to_string(),
                    got: raw.to_string(),
                })?;
                let cleaned_name = collapse_whitespace(name_part);
                let provided_name =
                    (!cleaned_name.is_empty()).then(|| name_part.trim().to_string());
                return Ok((
                    id,
                    PeerCheck {
                        param: param.to_string(),
                        id,
                        raw: raw.to_string(),
                        provided_name,
                    },
                ));
            }
        }
    }

    Err(HumanPeerError::InvalidFormat {
        param: param.to_string(),
        got: raw.to_string(),
    })
}

/// Split a `"<name> (<id>)"` string into `(name, bare_id)` when both parts are non-empty.
pub fn split_named_id(raw: &str) -> Option<(&str, i64)> {
    let without_close = raw.trim().strip_suffix(')')?;
    let (name_part, id_part) = without_close.rsplit_once('(')?;
    let id = to_positive_bare_id(id_part.trim().parse::<i64>().ok()?)?;
    let name = name_part.trim();
    (!normalize_name(name).is_empty()).then_some((name, id))
}

/// Resolved Telegram entity metadata used to verify `chat_name` / `"<name> (<id>)"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntityIdentity {
    /// A private chat / user (DM).
    User {
        id: i64,
        first_name: String,
        last_name: String,
        usernames: Vec<String>,
    },
    /// A group, supergroup, channel, or community.
    Chat {
        id: i64,
        title: String,
        usernames: Vec<String>,
    },
}

fn push_username(out: &mut Vec<String>, candidate: Option<&str>) {
    let Some(raw) = candidate else {
        return;
    };
    let clean = raw.trim().trim_start_matches('@');
    if clean.is_empty() {
        return;
    }
    if !out.iter().any(|u| u.eq_ignore_ascii_case(clean)) {
        out.push(clean.to_string());
    }
}

fn collect_tl_usernames(
    primary: Option<&str>,
    extra: Option<&[tl::enums::Username]>,
) -> Vec<String> {
    let mut out = Vec::new();
    push_username(&mut out, primary);
    if let Some(list) = extra {
        for item in list {
            let tl::enums::Username::Username(u) = item;
            if u.active {
                push_username(&mut out, Some(u.username.as_str()));
            }
        }
    }
    out
}

impl EntityIdentity {
    pub fn user(
        id: i64,
        first_name: impl Into<String>,
        last_name: impl Into<String>,
        username: Option<&str>,
    ) -> Self {
        let mut usernames = Vec::new();
        push_username(&mut usernames, username);
        Self::User {
            id,
            first_name: first_name.into(),
            last_name: last_name.into(),
            usernames,
        }
    }

    pub fn chat(id: i64, title: impl Into<String>, username: Option<&str>) -> Self {
        let mut usernames = Vec::new();
        push_username(&mut usernames, username);
        Self::Chat {
            id,
            title: title.into(),
            usernames,
        }
    }

    pub fn from_peer(peer: &Peer) -> Option<Self> {
        match peer {
            Peer::User(u) => Self::from_tl_user(&u.raw),
            Peer::Group(g) => Self::from_tl_chat(&g.raw),
            Peer::Channel(c) => {
                let usernames =
                    collect_tl_usernames(c.raw.username.as_deref(), c.raw.usernames.as_deref());
                Some(Self::Chat {
                    id: c.id().bare_id_unchecked(),
                    title: c.title().to_string(),
                    usernames,
                })
            }
            Peer::Community(c) => Some(Self::Chat {
                id: c.id().bare_id_unchecked(),
                title: c.title().to_string(),
                usernames: Vec::new(),
            }),
        }
    }

    pub fn from_tl_user(user: &tl::enums::User) -> Option<Self> {
        match user {
            tl::enums::User::Empty(_) => None,
            tl::enums::User::User(u) => {
                let usernames = collect_tl_usernames(u.username.as_deref(), u.usernames.as_deref());
                Some(Self::User {
                    id: u.id,
                    first_name: u.first_name.clone().unwrap_or_default(),
                    last_name: u.last_name.clone().unwrap_or_default(),
                    usernames,
                })
            }
        }
    }

    pub fn from_tl_chat(chat: &tl::enums::Chat) -> Option<Self> {
        match chat {
            tl::enums::Chat::Empty(_) => None,
            tl::enums::Chat::Chat(c) => Some(Self::Chat {
                id: c.id,
                title: c.title.clone(),
                usernames: Vec::new(),
            }),
            tl::enums::Chat::Forbidden(c) => Some(Self::Chat {
                id: c.id,
                title: c.title.clone(),
                usernames: Vec::new(),
            }),
            tl::enums::Chat::Channel(c) => {
                let usernames = collect_tl_usernames(c.username.as_deref(), c.usernames.as_deref());
                Some(Self::Chat {
                    id: c.id,
                    title: c.title.clone(),
                    usernames,
                })
            }
            tl::enums::Chat::ChannelForbidden(c) => Some(Self::Chat {
                id: c.id,
                title: c.title.clone(),
                usernames: Vec::new(),
            }),
            tl::enums::Chat::Community(c) => Some(Self::Chat {
                id: c.id,
                title: c.title.clone(),
                usernames: Vec::new(),
            }),
            tl::enums::Chat::CommunityForbidden(c) => Some(Self::Chat {
                id: c.id,
                title: c.title.clone(),
                usernames: Vec::new(),
            }),
        }
    }

    pub fn from_stored_chat(c: &crate::store::Chat) -> Self {
        if c.kind == "user" {
            Self::user(c.id, c.name.clone(), "", c.username.as_deref())
        } else {
            Self::chat(c.id, c.name.clone(), c.username.as_deref())
        }
    }

    pub fn from_stored_contact(c: &crate::store::Contact) -> Self {
        Self::user(
            c.user_id,
            c.first_name.clone(),
            c.last_name.clone(),
            c.username.as_deref(),
        )
    }

    pub fn id(&self) -> i64 {
        match self {
            Self::User { id, .. } | Self::Chat { id, .. } => *id,
        }
    }

    pub fn usernames(&self) -> &[String] {
        match self {
            Self::User { usernames, .. } | Self::Chat { usernames, .. } => usernames,
        }
    }

    pub fn primary_username(&self) -> Option<&str> {
        self.usernames().first().map(String::as_str)
    }

    /// Exact display name (collapsed whitespace): title for groups/channels,
    /// full name (`first_name` + `last_name`, or `first_name` alone) for DMs.
    pub fn display_name(&self) -> String {
        match self {
            Self::User {
                first_name,
                last_name,
                ..
            } => user_full_name(first_name, last_name),
            Self::Chat { title, .. } => collapse_whitespace(title),
        }
    }

    /// Check whether `candidate` matches this entity under the normalization rules:
    /// - Groups, supergroups, channels: `title`, `@username` (if public), or `title (@username)`.
    /// - Private chats (DMs): full name (`first_name` + `last_name`, or `first_name` if no last
    ///   name), `@username` (if set), or `Full Name (@username)`.
    pub fn matches_name(&self, candidate: &str) -> bool {
        let norm = normalize_name(candidate);
        if norm.is_empty() {
            return false;
        }
        let base = normalize_name(&self.display_name());
        if !base.is_empty() && norm == base {
            return true;
        }
        for u in self.usernames() {
            let handle = format!("@{}", u.to_lowercase());
            if norm == handle {
                return true;
            }
            if !base.is_empty() && norm == format!("{base} ({handle})") {
                return true;
            }
        }
        false
    }

    /// Human-readable description of the actual entity for error messages.
    pub fn actual_label(&self) -> String {
        let name = self.display_name();
        match (name.is_empty(), self.primary_username()) {
            (false, Some(u)) => format!("{name:?} (@{u})"),
            (false, None) => format!("{name:?}"),
            (true, Some(u)) => format!("@{u}"),
            (true, None) => format!("(unnamed peer {})", self.id()),
        }
    }

    /// Canonical `"<name> (<id>)"` string for retry hints.
    pub fn retry_target(&self) -> String {
        let name = self.display_name();
        if !name.is_empty() {
            format!("{name} ({})", self.id())
        } else if let Some(u) = self.primary_username() {
            format!("@{u} ({})", self.id())
        } else {
            self.id().to_string()
        }
    }

    /// Validate a [`PeerCheck`] against this resolved entity.
    pub fn verify(&self, check: &PeerCheck) -> std::result::Result<(), HumanPeerError> {
        let Some(ref provided) = check.provided_name else {
            return Err(HumanPeerError::MissingNameResolved {
                param: check.param.clone(),
                id: check.id,
                actual: self.actual_label(),
                retry: self.retry_target(),
            });
        };
        if self.matches_name(provided) {
            Ok(())
        } else {
            Err(HumanPeerError::NameMismatch {
                param: check.param.clone(),
                id: check.id,
                provided: provided.clone(),
                actual: self.actual_label(),
                retry: self.retry_target(),
            })
        }
    }
}

impl App {
    /// Resolve a bare peer ID to its live Telegram [`EntityIdentity`].
    pub async fn resolve_entity_identity(&self, id: i64) -> Result<EntityIdentity> {
        let mut candidates: Vec<PeerRef> = Vec::new();
        let mut push_candidate = |peer_ref: PeerRef| {
            if !candidates.iter().any(|c| c.id == peer_ref.id) {
                candidates.push(peer_ref);
            }
        };

        // 1. Prefer the stored kind + session/stored access_hash so one direct RPC suffices.
        if let Ok(store) = self.get_store().await {
            if let Ok(Some(chat)) = store.get_chat(id).await {
                match chat.kind.as_str() {
                    "user" => {
                        let pid = PeerId::user_unchecked(id);
                        if let Some(info) = self.tg.session.peer(pid).await.ok().flatten() {
                            push_candidate(PeerRef {
                                id: pid,
                                auth: info.auth().unwrap_or_default(),
                            });
                        } else if let Some(hash) = chat.access_hash {
                            push_candidate(PeerRef {
                                id: pid,
                                auth: PeerAuth::from_hash(hash),
                            });
                        }
                    }
                    "channel" | "supergroup" | "group" => {
                        let ch_pid = PeerId::channel_unchecked(id);
                        if let Some(info) = self.tg.session.peer(ch_pid).await.ok().flatten() {
                            push_candidate(PeerRef {
                                id: ch_pid,
                                auth: info.auth().unwrap_or_default(),
                            });
                        } else if let Some(hash) = chat.access_hash {
                            push_candidate(PeerRef {
                                id: ch_pid,
                                auth: PeerAuth::from_hash(hash),
                            });
                        } else if chat.kind == "group" && id > 0 && id <= 999_999_999_999 {
                            push_candidate(PeerRef {
                                id: PeerId::chat_unchecked(id),
                                auth: PeerAuth::default(),
                            });
                        }
                    }
                    _ => {}
                }
            }
        }

        // 2. Check all session peer caches regardless of local store state.
        let ch_pid = PeerId::channel_unchecked(id);
        if let Some(info) = self.tg.session.peer(ch_pid).await.ok().flatten() {
            push_candidate(PeerRef {
                id: ch_pid,
                auth: info.auth().unwrap_or_default(),
            });
        }
        let user_pid = PeerId::user_unchecked(id);
        if let Some(info) = self.tg.session.peer(user_pid).await.ok().flatten() {
            push_candidate(PeerRef {
                id: user_pid,
                auth: info.auth().unwrap_or_default(),
            });
        }
        if id > 0 && id <= 999_999_999_999 {
            let chat_pid = PeerId::chat_unchecked(id);
            if let Some(info) = self.tg.session.peer(chat_pid).await.ok().flatten() {
                push_candidate(PeerRef {
                    id: chat_pid,
                    auth: info.auth().unwrap_or_default(),
                });
            }
        }

        for candidate in candidates {
            if let Ok(peer) = self.tg.client.resolve_peer(candidate).await {
                if let Some(entity) = EntityIdentity::from_peer(&peer) {
                    return Ok(entity);
                }
            }
        }

        // 3. Fall back to live active dialogs.
        let mut dialogs = self.tg.client.iter_dialogs();
        while let Some(dialog) = dialogs
            .next()
            .await
            .with_context(|| format!("Failed to iterate dialogs while resolving peer {id}"))?
        {
            let peer = dialog.peer();
            if peer.id().bare_id_unchecked() == id {
                if let Some(entity) = EntityIdentity::from_peer(peer) {
                    return Ok(entity);
                }
            }
        }

        // 4. Check archived dialogs.
        if let Ok(archived) = self.fetch_archived_dialogs().await {
            for peer in &archived {
                if peer.id().bare_id_unchecked() == id {
                    if let Some(entity) = EntityIdentity::from_peer(peer) {
                        return Ok(entity);
                    }
                }
            }
        }

        // 5. Check Telegram contacts (covers contacts without an open dialog).
        if let Ok(tl::enums::contacts::Contacts::Contacts(c)) = self
            .tg
            .client
            .invoke(&tl::functions::contacts::GetContacts { hash: 0 })
            .await
        {
            for user in &c.users {
                if let Some(entity) = EntityIdentity::from_tl_user(user) {
                    if entity.id() == id {
                        return Ok(entity);
                    }
                }
            }
        }

        anyhow::bail!(
            "Chat or user {id} could not be resolved on Telegram. \
             Run `sync` or `chats_list` to verify the ID."
        )
    }
}

async fn resolve_from_store(store_dir: &str, id: i64) -> Result<Option<EntityIdentity>> {
    let store = Store::open(store_dir).await?;
    if let Some(chat) = store.get_chat(id).await? {
        return Ok(Some(EntityIdentity::from_stored_chat(&chat)));
    }
    if let Some(contact) = store.get_contact(id).await? {
        return Ok(Some(EntityIdentity::from_stored_contact(&contact)));
    }
    Ok(None)
}

/// Verify all [`PeerCheck`] items passed via [`VERIFY_PEERS_ENV`] before running `cli.command`.
pub async fn verify_cli_peers(cli: &Cli, raw_checks: &str) -> Result<()> {
    let checks: Vec<PeerCheck> =
        serde_json::from_str(raw_checks).context("invalid MCP peer verification payload")?;
    if checks.is_empty() {
        return Ok(());
    }

    let is_local_chat_delete = matches!(
        &cli.command,
        crate::cmd::Command::Chats {
            cmd: crate::cmd::chats::ChatsCommand::Delete { .. }
        }
    );
    let store_dir = cli.store_dir();
    let session_exists = std::path::Path::new(&store_dir).join("session.db").exists();

    let mut cache: HashMap<i64, EntityIdentity> = HashMap::new();

    if is_local_chat_delete {
        // `chats delete` deletes a row from the local SQLite database (including chats
        // the user may already have left on Telegram). Prefer live Telegram when logged
        // in, and fall back to the local database row.
        let mut app = if session_exists {
            App::new(cli).await.ok()
        } else {
            None
        };
        let result = async {
            for check in &checks {
                if let std::collections::hash_map::Entry::Vacant(entry) = cache.entry(check.id) {
                    let live = match app.as_ref() {
                        Some(a) => a.resolve_entity_identity(check.id).await.ok(),
                        None => None,
                    };
                    let resolved = match live {
                        Some(entity) => Some(entity),
                        None => resolve_from_store(&store_dir, check.id).await?,
                    };
                    match resolved {
                        Some(entity) => {
                            entry.insert(entity);
                        }
                        None if check.provided_name.is_none() => {
                            return Err(HumanPeerError::MissingNameUnresolved {
                                param: check.param.clone(),
                                got: check.raw.clone(),
                            }
                            .into());
                        }
                        None => {
                            anyhow::bail!("Chat {} not found in local database", check.id);
                        }
                    }
                }
                cache[&check.id].verify(check)?;
            }
            Ok(())
        }
        .await;
        if let Some(a) = app.take() {
            a.tg.close().await;
        }
        return result;
    }

    // If any check is already missing a name (`"12345"` or `"(12345)"`), try to enrich the
    // rejection error with the real chat name from Telegram (or the local store when offline),
    // without masking the format error behind NotAuthenticated.
    if let Some(missing) = checks.iter().find(|c| c.provided_name.is_none()) {
        let mut resolved = None;
        if session_exists {
            if let Ok(app) = App::new(cli).await {
                resolved = app.resolve_entity_identity(missing.id).await.ok();
                app.tg.close().await;
            }
        }
        if resolved.is_none() {
            resolved = resolve_from_store(&store_dir, missing.id)
                .await
                .ok()
                .flatten();
        }
        return match resolved {
            Some(entity) => Err(HumanPeerError::MissingNameResolved {
                param: missing.param.clone(),
                id: missing.id,
                actual: entity.actual_label(),
                retry: entity.retry_target(),
            }
            .into()),
            None => Err(HumanPeerError::MissingNameUnresolved {
                param: missing.param.clone(),
                got: missing.raw.clone(),
            }
            .into()),
        };
    }

    // Live Telegram verification for all Telegram-acting commands.
    let app = App::new(cli).await?;
    let result = async {
        for check in &checks {
            if let std::collections::hash_map::Entry::Vacant(entry) = cache.entry(check.id) {
                let entity = app.resolve_entity_identity(check.id).await?;
                entry.insert(entity);
            }
            cache[&check.id].verify(check)?;
        }
        Ok(())
    }
    .await;
    app.tg.close().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_tl_user(
        id: i64,
        first_name: Option<&str>,
        last_name: Option<&str>,
        username: Option<&str>,
        extra_usernames: Option<Vec<(&str, bool)>>,
    ) -> tl::enums::User {
        tl::enums::User::User(tl::types::User {
            is_self: false,
            contact: false,
            mutual_contact: false,
            deleted: false,
            bot: false,
            bot_chat_history: false,
            bot_nochats: false,
            verified: false,
            restricted: false,
            min: false,
            bot_inline_geo: false,
            support: false,
            scam: false,
            apply_min_photo: false,
            fake: false,
            bot_attach_menu: false,
            premium: false,
            attach_menu_enabled: false,
            bot_can_edit: false,
            close_friend: false,
            stories_hidden: false,
            stories_unavailable: false,
            contact_require_premium: false,
            bot_business: false,
            bot_has_main_app: false,
            bot_forum_view: false,
            bot_forum_can_manage_topics: false,
            bot_can_manage_bots: false,
            bot_guestchat: false,
            bot_guard: false,
            bot_forum_sidebar: false,
            id,
            access_hash: Some(999),
            first_name: first_name.map(str::to_string),
            last_name: last_name.map(str::to_string),
            username: username.map(str::to_string),
            phone: None,
            photo: None,
            status: None,
            bot_info_version: None,
            restriction_reason: None,
            bot_inline_placeholder: None,
            lang_code: None,
            emoji_status: None,
            usernames: extra_usernames.map(|items| {
                items
                    .into_iter()
                    .map(|(u, active)| {
                        tl::enums::Username::Username(tl::types::Username {
                            editable: false,
                            active,
                            deletable: false,
                            expired: false,
                            username: u.to_string(),
                        })
                    })
                    .collect()
            }),
            stories_max_id: None,
            color: None,
            profile_color: None,
            bot_active_users: None,
            bot_verification_icon: None,
            send_paid_messages_stars: None,
            linked_community_id: None,
        })
    }

    #[test]
    fn group_and_channel_matching_with_and_without_username() {
        let private_group = EntityIdentity::chat(400500600, "Core Team", None);
        assert!(private_group.matches_name("Core Team"));
        assert!(private_group.matches_name("  core   team  "));
        assert!(!private_group.matches_name("@core_team"));
        assert!(!private_group.matches_name("Core Team (@core_team)"));
        assert!(!private_group.matches_name("Other Team"));
        assert!(!private_group.matches_name("   "));

        let public_channel = EntityIdentity::chat(700800900, "Release Notes", Some("rel_notes"));
        assert!(public_channel.matches_name("Release Notes"));
        assert!(public_channel.matches_name("@rel_notes"));
        assert!(public_channel.matches_name("@REL_NOTES"));
        assert!(public_channel.matches_name("Release Notes (@rel_notes)"));
        assert!(public_channel.matches_name("  release  notes   (@REL_NOTES) "));
        assert!(!public_channel.matches_name("rel_notes"));
        assert!(!public_channel.matches_name("Release Notes (@wrong)"));
    }

    #[test]
    fn dm_matching_with_and_without_username_and_last_name() {
        let full_dm = EntityIdentity::user(100200300, "Alice", "Example", Some("alice_ex"));
        assert!(full_dm.matches_name("Alice Example"));
        assert!(full_dm.matches_name("@alice_ex"));
        assert!(full_dm.matches_name("Alice Example (@alice_ex)"));
        assert!(!full_dm.matches_name("Alice"));
        assert!(!full_dm.matches_name("alice_ex"));
        assert!(!full_dm.matches_name("Bob Sample"));

        let first_only_no_handle = EntityIdentity::user(100200301, "Plato", "", None);
        assert_eq!(first_only_no_handle.display_name(), "Plato");
        assert!(first_only_no_handle.matches_name("Plato"));
        assert!(first_only_no_handle.matches_name("  plato "));
        assert!(!first_only_no_handle.matches_name("@plato"));

        let first_only_with_handle =
            EntityIdentity::user(100200302, "Plato", "", Some("plato_handle"));
        assert!(first_only_with_handle.matches_name("Plato"));
        assert!(first_only_with_handle.matches_name("@plato_handle"));
        assert!(first_only_with_handle.matches_name("Plato (@plato_handle)"));
    }

    #[test]
    fn tl_user_collects_active_usernames_and_skips_inactive_or_empty() {
        let empty = tl::enums::User::Empty(tl::types::UserEmpty { id: 1 });
        assert!(EntityIdentity::from_tl_user(&empty).is_none());

        let raw = sample_tl_user(
            100200300,
            Some("Alice"),
            Some("Example"),
            None,
            Some(vec![("alice_active", true), ("alice_old", false)]),
        );
        let entity = EntityIdentity::from_tl_user(&raw).expect("non-empty user");
        assert!(entity.matches_name("Alice Example"));
        assert!(entity.matches_name("@alice_active"));
        assert!(entity.matches_name("Alice Example (@alice_active)"));
        assert!(!entity.matches_name("@alice_old"));
    }

    #[test]
    fn normalization_handles_whitespace_unicode_and_parentheses_in_titles() {
        let unicode_group = EntityIdentity::chat(400500601, "  Équipe   Déploiement \t", None);
        assert!(unicode_group.matches_name("équipe déploiement"));
        assert!(unicode_group.matches_name("\nÉQUIPE\t\tDÉPLOIEMENT  "));

        let parens_group = EntityIdentity::chat(400500602, "Ops (Prod)", Some("ops_prod"));
        let (id1, check1) = parse_human_peer_arg("chat", "Ops (Prod) (400500602)")
            .expect("parse title with parens");
        assert_eq!(id1, 400500602);
        assert!(parens_group.verify(&check1).is_ok());

        let (id2, check2) = parse_human_peer_arg("chat", "Ops (Prod) (@ops_prod) (-1001400500602)")
            .expect("parse marked channel id");
        assert_eq!(id2, 1_400_500_602);
        assert_eq!(
            EntityIdentity::chat(1_400_500_602, "Ops (Prod)", Some("ops_prod")).verify(&check2),
            Ok(())
        );
    }

    #[test]
    fn mismatch_and_missing_name_errors_include_actual_name_and_retry_hint() {
        let entity = EntityIdentity::user(100200300, "Alice", "Example", Some("alice_ex"));

        let (_, wrong_check) =
            parse_human_peer_arg("to", "Bob Sample (100200300)").expect("valid syntax");
        let err = entity
            .verify(&wrong_check)
            .expect_err("wrong name must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("chat name mismatch for `to` (ID 100200300)"),
            "{msg}"
        );
        assert!(msg.contains("\"Bob Sample\""), "{msg}");
        assert!(msg.contains("\"Alice Example\" (@alice_ex)"), "{msg}");
        assert!(msg.contains("\"Alice Example (100200300)\""), "{msg}");

        let (bare_id, bare_check) =
            parse_human_peer_arg("to", "100200300").expect("bare id defers to verifier");
        assert_eq!(bare_id, 100200300);
        assert!(bare_check.provided_name.is_none());
        let bare_err = entity
            .verify(&bare_check)
            .expect_err("bare id must be rejected");
        assert!(
            bare_err
                .to_string()
                .contains("\"Alice Example (100200300)\""),
            "{bare_err}"
        );

        let (_, empty_name_check) =
            parse_human_peer_arg("to", "   (100200300) ").expect("empty name defers to verifier");
        assert!(entity.verify(&empty_name_check).is_err());

        for bad in [
            "",
            "Alice Example",
            "@alice_ex",
            "Alice Example (@alice_ex)",
            "0",
            "Alice (0)",
            "Alice (-1000000000000)",
        ] {
            assert!(
                parse_human_peer_arg("to", bad).is_err(),
                "expected {bad:?} to fail format parsing"
            );
        }
    }
}
