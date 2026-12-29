//! Cloud reads: answer read commands from Telegram, with no prior `sync`.
//!
//! Results come only from Telegram. The local database is written afterwards,
//! as a cache for `--source local`, and never read to fill a gap: a failed read
//! is an error. A read that could not cover everything says so in
//! [`MessageRead::notes`].

pub(crate) mod telegram;
#[cfg(test)]
mod tests;

use crate::app::App;
use crate::store::{
    Chat, Contact, Message, SearchMessagesParams, SenderFilter, Store, Topic, ANY_MEDIA,
};
use crate::Cli;
use anyhow::{Context, Result};
use clap::ValueEnum;
use std::cmp::Reverse;
use std::collections::HashSet;
use telegram::{is_refused, ChatRequest, CloudChat, GlobalRequest, Telegram, GENERAL_TOPIC};

/// Where a read command gets its data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Source {
    /// The local database: works offline, can be stale or have gaps
    Local,
    /// Telegram, live: needs no sync
    Cloud,
}

impl Source {
    /// The source to use, given `--source` and an older flag that also means
    /// cloud (`--global`, `--fetch`). The CLI default is the local database.
    pub fn pick(source: Option<Source>, cloud_flag: bool, flag: &str) -> Result<Source> {
        match (source, cloud_flag) {
            (Some(Source::Local), true) => {
                anyhow::bail!("{flag} reads from Telegram; it cannot be used with --source local")
            }
            (_, true) => Ok(Source::Cloud),
            (Some(source), false) => Ok(source),
            (None, false) => Ok(Source::Local),
        }
    }
}

/// Media types a cloud read can filter on, as stored in `media_type`.
const MEDIA_TYPES: &[&str] = &[
    ANY_MEDIA, "photo", "video", "audio", "document", "sticker", "contact", "poll", "geo",
    "geolive", "venue", "dice", "webpage",
];

/// Requests one message read may make on top of those its limit needs. It
/// bounds scans for rare matches, at about 100 messages per request.
const EXTRA_REQUESTS: usize = 100;
const MESSAGES_PER_REQUEST: usize = 100;
/// Unreadable chats named in a note before the rest are only counted.
const NAMED_CHATS: usize = 5;

const FAILED: &str = "Telegram read failed. Nothing was read from the local database; \
     use source `local` for offline data, which can be stale";

/// Requests a read may still make.
struct Budget(usize);

impl Budget {
    fn for_limit(limit: usize) -> Self {
        Self((limit / MESSAGES_PER_REQUEST).saturating_add(EXTRA_REQUESTS))
    }

    fn spend(&mut self) -> bool {
        let left = self.0 > 0;
        self.0 = self.0.saturating_sub(1);
        left
    }
}

/// Messages from Telegram, newest first.
#[derive(Debug, Default)]
pub(crate) struct MessageRead {
    pub messages: Vec<Message>,
    /// Chats of `messages`, fully known.
    pub chats: Vec<Chat>,
    /// Chats of `messages` from a global search, without their archived flag.
    pub partial_chats: Vec<Chat>,
    /// Why the result may miss messages. Empty when it is complete.
    pub notes: Vec<String>,
}

impl MessageRead {
    fn note_budget(&mut self) {
        self.notes.push(
            "Incomplete: stopped at the request limit before covering every message. \
             Narrow the read with chat, after or before."
                .to_string(),
        );
    }

    fn finish(mut self, limit: usize) -> Self {
        sort_newest_first(&mut self.messages);
        self.messages.truncate(limit);
        let used: HashSet<i64> = self.messages.iter().map(|m| m.chat_id).collect();
        self.chats.retain(|c| used.contains(&c.id));
        self.partial_chats.retain(|c| used.contains(&c.id));
        self
    }
}

fn sort_newest_first(messages: &mut [Message]) {
    messages.sort_by_key(|m| (Reverse(m.ts), m.chat_id, Reverse(m.id)));
}

/// A read's filters after checking them, with the sender's own ID resolved.
struct Filter<'a> {
    params: &'a SearchMessagesParams,
    query: Option<&'a str>,
    from: Option<SenderFilter>,
}

impl Filter<'_> {
    /// Every filter except the text query, which only Telegram's own search
    /// can judge. Runs on each message, whatever the server claims to filter.
    fn accepts(&self, m: &Message, chat: &Chat) -> bool {
        let p = self.params;
        self.accepts_chat(chat)
            && p.topic_id.is_none_or(|topic| {
                m.topic_id == Some(topic) || (topic == GENERAL_TOPIC && m.topic_id.is_none())
            })
            && match self.from {
                None => true,
                Some(SenderFilter::Me) => m.from_me,
                Some(SenderFilter::UserId(id)) => m.sender_id == id,
            }
            && match p.media_type.as_deref() {
                None => true,
                Some(ANY_MEDIA) => m.media_type.is_some(),
                Some(wanted) => m.media_type.as_deref() == Some(wanted),
            }
            && p.after.is_none_or(|after| m.ts >= after)
            && p.before.is_none_or(|before| m.ts < before)
    }

    fn accepts_chat(&self, chat: &Chat) -> bool {
        let p = self.params;
        p.chat_id.is_none_or(|id| id == chat.id)
            && !p.ignore_chats.contains(&chat.id)
            && !(p.ignore_channels && chat.kind == "channel")
    }

    /// False when no message in `chat` can be from the wanted sender, so an
    /// all-chats read need not scan it.
    fn sender_can_be_in(&self, chat: &CloudChat) -> bool {
        match (self.from, chat.chat.kind.as_str()) {
            (Some(SenderFilter::UserId(id)), "user") => chat.chat.id == id,
            (Some(SenderFilter::Me), "channel") => chat.can_post,
            _ => true,
        }
    }

    fn photos_only(&self) -> bool {
        self.params.media_type.as_deref() == Some("photo")
    }
}

fn checked_limit(limit: i64) -> Result<usize> {
    usize::try_from(limit).map_err(|_| anyhow::anyhow!("limit must be 0 or more, got {limit}"))
}

/// Reject filters a cloud read cannot honour, before any request is made.
fn check_params(params: &SearchMessagesParams) -> Result<()> {
    checked_limit(params.limit)?;
    if params.topic_id.is_some() && params.chat_id.is_none() {
        anyhow::bail!("a topic filter needs a chat when reading from Telegram");
    }
    if let Some(media_type) = params.media_type.as_deref() {
        if !MEDIA_TYPES.contains(&media_type) {
            anyhow::bail!(
                "unknown media type {media_type:?}; use one of: {}",
                MEDIA_TYPES.join(", ")
            );
        }
    }
    Ok(())
}

/// Read messages that match `params` from Telegram, newest first.
pub(crate) async fn read_messages<T: Telegram>(
    tg: &T,
    params: &SearchMessagesParams,
) -> Result<MessageRead> {
    let limit = checked_limit(params.limit)?;
    read_with_budget(tg, params, limit, Budget::for_limit(limit)).await
}

/// Read every match, however many requests it takes.
pub(crate) async fn read_all_messages<T: Telegram>(
    tg: &T,
    params: &SearchMessagesParams,
) -> Result<MessageRead> {
    let limit = checked_limit(params.limit)?;
    read_with_budget(tg, params, limit, Budget(usize::MAX)).await
}

async fn read_with_budget<T: Telegram>(
    tg: &T,
    params: &SearchMessagesParams,
    limit: usize,
    mut budget: Budget,
) -> Result<MessageRead> {
    check_params(params)?;
    if limit == 0 {
        return Ok(MessageRead::default());
    }
    let from = match params.from {
        // This account's private messages carry no sender ID.
        Some(SenderFilter::UserId(id)) if tg.self_id().await? == id => Some(SenderFilter::Me),
        from => from,
    };
    let filter = Filter {
        params,
        query: params
            .query
            .as_deref()
            .map(str::trim)
            .filter(|q| !q.is_empty()),
        from,
    };

    let read = match (params.chat_id, filter.query) {
        (Some(chat_id), _) => read_one_chat(tg, chat_id, &filter, limit, &mut budget).await?,
        (None, Some(text)) => search_everywhere(tg, text, &filter, limit, &mut budget).await?,
        (None, None) => read_every_chat(tg, &filter, limit, &mut budget).await?,
    };
    Ok(read.finish(limit))
}

/// Matches in one chat, and whether they are all there is up to `limit`.
struct ChatScan {
    messages: Vec<Message>,
    complete: bool,
}

async fn scan_chat<T: Telegram>(
    tg: &T,
    chat: &CloudChat,
    filter: &Filter<'_>,
    after: Option<chrono::DateTime<chrono::Utc>>,
    limit: usize,
    budget: &mut Budget,
) -> Result<ChatScan> {
    let mut request = ChatRequest {
        text: filter.query,
        from: filter.from,
        topic_id: filter.params.topic_id,
        photos_only: filter.photos_only(),
        after,
        before: filter.params.before,
        before_id: None,
    };
    let mut messages = Vec::new();
    loop {
        if !budget.spend() {
            return Ok(ChatScan {
                messages,
                complete: false,
            });
        }
        let page = tg.chat_page(chat, &request).await?;
        for m in page.messages {
            // Pages run newest first, so everything after this is older too.
            if after.is_some_and(|after| m.ts < after) {
                return Ok(ChatScan {
                    messages,
                    complete: true,
                });
            }
            if filter.accepts(&m, &chat.chat) {
                messages.push(m);
                if messages.len() == limit {
                    return Ok(ChatScan {
                        messages,
                        complete: true,
                    });
                }
            }
        }
        match page.next {
            None => {
                return Ok(ChatScan {
                    messages,
                    complete: true,
                })
            }
            Some(next) if request.before_id.is_some_and(|previous| next >= previous) => {
                anyhow::bail!(
                    "Telegram repeated a page of chat {} (message {next})",
                    chat.chat.id
                )
            }
            next => request.before_id = next,
        }
    }
}

async fn read_one_chat<T: Telegram>(
    tg: &T,
    chat_id: i64,
    filter: &Filter<'_>,
    limit: usize,
    budget: &mut Budget,
) -> Result<MessageRead> {
    let chat = tg.chat(chat_id).await?;
    if filter.params.topic_id.is_some() {
        require_forum(&chat.chat)?;
    }
    if !filter.accepts_chat(&chat.chat) {
        return Ok(MessageRead::default());
    }
    let scan = scan_chat(tg, &chat, filter, filter.params.after, limit, budget).await?;
    let mut read = MessageRead {
        messages: scan.messages,
        chats: vec![chat.chat],
        ..Default::default()
    };
    if !scan.complete {
        read.note_budget();
    }
    Ok(read)
}

/// Telegram has no "all messages" request, so walk the chats from the most
/// recently active one and stop when the rest are too old to matter.
async fn read_every_chat<T: Telegram>(
    tg: &T,
    filter: &Filter<'_>,
    limit: usize,
    budget: &mut Budget,
) -> Result<MessageRead> {
    let mut dialogs = tg.dialogs().await?;
    // Chats with no known date come first: they can never be ruled out.
    dialogs.sort_by_key(|c| {
        let age = c.chat.last_message_ts.map(Reverse);
        (age.is_some(), age, c.chat.id)
    });

    let mut read = MessageRead::default();
    let mut refused: Vec<String> = Vec::new();
    for chat in dialogs {
        if !filter.accepts_chat(&chat.chat) || !filter.sender_can_be_in(&chat) {
            continue;
        }
        let oldest_kept = (read.messages.len() == limit)
            .then(|| read.messages.last().map(|m| m.ts))
            .flatten();
        let after = filter.params.after.max(oldest_kept);
        if let (Some(last), Some(after)) = (chat.chat.last_message_ts, after) {
            if last < after {
                break;
            }
        }
        match scan_chat(tg, &chat, filter, after, limit, budget).await {
            Ok(scan) => {
                read.messages.extend(scan.messages);
                sort_newest_first(&mut read.messages);
                read.messages.truncate(limit);
                read.chats.push(chat.chat);
                if !scan.complete {
                    read.note_budget();
                    break;
                }
            }
            Err(e) if is_refused(&e) => {
                refused.push(format!("{} ({}): {e:#}", chat.chat.name, chat.chat.id));
            }
            Err(e) => return Err(e),
        }
    }
    if !refused.is_empty() {
        let more = refused.len().saturating_sub(NAMED_CHATS);
        refused.truncate(NAMED_CHATS);
        let mut note = format!(
            "Incomplete: Telegram refused to read {}",
            refused.join("; ")
        );
        if more > 0 {
            note.push_str(&format!("; and {more} more chats"));
        }
        read.notes.push(note);
    }
    Ok(read)
}

async fn search_everywhere<T: Telegram>(
    tg: &T,
    text: &str,
    filter: &Filter<'_>,
    limit: usize,
    budget: &mut Budget,
) -> Result<MessageRead> {
    let mut request = GlobalRequest {
        text,
        photos_only: filter.photos_only(),
        after: filter.params.after,
        before: filter.params.before,
        cursor: None,
    };
    let mut read = MessageRead::default();
    let mut seen = HashSet::new();
    loop {
        if !budget.spend() {
            read.note_budget();
            return Ok(read);
        }
        let page = tg.global_page(&request).await?;
        for m in page.messages {
            let chat = page
                .chats
                .iter()
                .find(|c| c.id == m.chat_id)
                .with_context(|| format!("Telegram sent no details for chat {}", m.chat_id))?;
            if filter.accepts(&m, chat) && seen.insert((m.chat_id, m.id)) {
                if !read.partial_chats.iter().any(|c| c.id == chat.id) {
                    read.partial_chats.push(chat.clone());
                }
                read.messages.push(m);
                if read.messages.len() == limit {
                    return Ok(read);
                }
            }
        }
        if page.next.is_some() && page.next == request.cursor {
            anyhow::bail!("Telegram repeated a page of search results");
        }
        match page.next {
            None => return Ok(read),
            next => request.cursor = next,
        }
    }
}

pub(crate) fn require_forum(chat: &Chat) -> Result<()> {
    if !chat.is_forum {
        anyhow::bail!("Chat {} ({}) is not a forum group", chat.name, chat.id);
    }
    Ok(())
}

pub(crate) async fn read_message<T: Telegram>(
    tg: &T,
    chat_id: i64,
    message_id: i64,
) -> Result<MessageRead> {
    let chat = tg.chat(chat_id).await?;
    let message = tg
        .message(&chat, message_id)
        .await?
        .with_context(|| format!("Message {message_id} not found in chat {chat_id} on Telegram"))?;
    Ok(MessageRead {
        messages: vec![message],
        chats: vec![chat.chat],
        ..Default::default()
    })
}

/// A message with its neighbours, in ID order (oldest first).
pub(crate) async fn read_context<T: Telegram>(
    tg: &T,
    chat_id: i64,
    message_id: i64,
    before: i64,
    after: i64,
) -> Result<MessageRead> {
    let (before, after) = (checked_limit(before)?, checked_limit(after)?);
    let chat = tg.chat(chat_id).await?;
    let target = tg
        .message(&chat, message_id)
        .await?
        .with_context(|| format!("Message {message_id} not found in chat {chat_id} on Telegram"))?;

    let mut messages = Vec::new();
    let mut before_id = Some(crate::app::buttons::msg_id_i32(message_id)?);
    while messages.len() < before && before_id.is_some() {
        let request = ChatRequest {
            before_id,
            ..Default::default()
        };
        let page = tg.chat_page(&chat, &request).await?;
        messages.extend(page.messages);
        before_id = page.next;
    }
    messages.truncate(before);
    messages.reverse();
    messages.push(target);
    if after > 0 {
        messages.extend(tg.messages_after(&chat, message_id, after).await?);
    }
    Ok(MessageRead {
        messages,
        chats: vec![chat.chat],
        ..Default::default()
    })
}

fn contains(text: &str, needle: &str) -> bool {
    text.to_lowercase().contains(needle)
}

/// The account's chats, most recently active first.
pub(crate) async fn list_chats<T: Telegram>(
    tg: &T,
    query: Option<&str>,
    limit: i64,
    archived: Option<bool>,
) -> Result<Vec<Chat>> {
    let limit = checked_limit(limit)?;
    let needle = query.map(str::to_lowercase);
    let mut chats: Vec<Chat> = tg
        .dialogs()
        .await?
        .into_iter()
        .map(|c| c.chat)
        .filter(|c| archived.is_none_or(|archived| c.archived == archived))
        .filter(|c| {
            needle.as_deref().is_none_or(|needle| {
                contains(&c.name, needle)
                    || c.username.as_deref().is_some_and(|u| contains(u, needle))
            })
        })
        .collect();
    chats.sort_by_key(|c| (Reverse(c.last_message_ts), c.id));
    chats.truncate(limit);
    Ok(chats)
}

pub(crate) async fn show_chat<T: Telegram>(tg: &T, chat_id: i64) -> Result<Chat> {
    Ok(tg.chat(chat_id).await?.chat)
}

/// The account's contacts by first name, optionally only those matching `query`.
pub(crate) async fn list_contacts<T: Telegram>(
    tg: &T,
    query: Option<&str>,
    limit: Option<i64>,
) -> Result<Vec<Contact>> {
    let limit = limit.map(checked_limit).transpose()?;
    let needle = query.map(str::to_lowercase);
    let mut contacts = tg.contacts().await?;
    if let Some(needle) = needle.as_deref() {
        contacts.retain(|c| {
            contains(&c.first_name, needle)
                || contains(&c.last_name, needle)
                || c.username.as_deref().is_some_and(|u| contains(u, needle))
                || c.phone.contains(needle)
        });
    }
    contacts.sort_by(|a, b| (&a.first_name, a.user_id).cmp(&(&b.first_name, b.user_id)));
    contacts.truncate(limit.unwrap_or(usize::MAX));
    Ok(contacts)
}

pub(crate) async fn show_contact<T: Telegram>(tg: &T, user_id: i64) -> Result<Contact> {
    tg.contacts()
        .await?
        .into_iter()
        .find(|c| c.user_id == user_id)
        .with_context(|| {
            format!(
                "User {user_id} is not in this account's Telegram contacts. \
                 `users show` reads any user."
            )
        })
}

pub(crate) async fn list_topics<T: Telegram>(tg: &T, chat_id: i64) -> Result<(Chat, Vec<Topic>)> {
    let chat = tg.chat(chat_id).await?;
    require_forum(&chat.chat)?;
    let mut topics = tg.topics(&chat).await?;
    topics.sort_by_key(|t| t.topic_id);
    Ok((chat.chat, topics))
}

/// Connect for a cloud read. Fails without touching the network when nobody
/// is logged in.
pub(crate) async fn connect(cli: &Cli) -> Result<App> {
    App::new(cli).await.context(FAILED)
}

/// Finish a cloud read: disconnect, and explain a failure.
pub(crate) async fn close<R>(app: App, result: Result<R>) -> Result<R> {
    app.tg.close().await;
    result.context(FAILED)
}

/// What a cloud read adds to the local database.
#[derive(Default)]
pub(crate) struct CacheEntry<'a> {
    pub messages: &'a [Message],
    pub chats: &'a [Chat],
    pub partial_chats: &'a [Chat],
    pub contacts: &'a [Contact],
    pub topics: &'a [Topic],
}

impl<'a> From<&'a MessageRead> for CacheEntry<'a> {
    fn from(read: &'a MessageRead) -> Self {
        Self {
            messages: &read.messages,
            chats: &read.chats,
            partial_chats: &read.partial_chats,
            ..Default::default()
        }
    }
}

/// Store a cloud result for later `--source local` reads. The result itself
/// is good either way, so a failure is only reported.
pub(crate) async fn cache<T: Telegram>(tg: &T, store: &Store, entry: CacheEntry<'_>) {
    if let Err(e) = try_cache(tg, store, entry).await {
        eprintln!("Note: this result was not cached locally: {e:#}");
    }
}

async fn try_cache<T: Telegram>(tg: &T, store: &Store, entry: CacheEntry<'_>) -> Result<()> {
    if !store.claim_account(tg.self_id().await?).await? {
        anyhow::bail!(
            "the local database holds data of another Telegram account; \
             use a separate --store per account"
        );
    }
    // Chats go first: local reads need a chat's kind to filter its messages.
    for c in entry.chats {
        cache_chat(store, c).await?;
    }
    for c in entry.partial_chats {
        if store.get_chat(c.id).await?.is_none() {
            cache_chat(store, c).await?;
        }
    }
    for c in entry.contacts {
        store
            .upsert_contact(
                c.user_id,
                c.username.as_deref(),
                &c.first_name,
                &c.last_name,
                &c.phone,
            )
            .await?;
    }
    store.save_topics(entry.topics).await?;
    store.cache_messages(entry.messages).await
}

async fn cache_chat(store: &Store, c: &Chat) -> Result<()> {
    store
        .upsert_chat(
            c.id,
            &c.kind,
            &c.name,
            c.username.as_deref(),
            c.last_message_ts,
            c.is_forum,
            c.access_hash,
            c.archived,
        )
        .await
}

/// Read messages from Telegram for a command, cache them and report gaps.
pub(crate) async fn fetch_messages(
    cli: &Cli,
    store: &Store,
    params: &SearchMessagesParams,
) -> Result<MessageRead> {
    check_params(params)?;
    let app = connect(cli).await?;
    let result = read_messages(&app, params).await;
    finish_messages(app, store, result).await
}

/// Cache a finished message read, disconnect, and print why it is incomplete.
pub(crate) async fn finish_messages(
    app: App,
    store: &Store,
    result: Result<MessageRead>,
) -> Result<MessageRead> {
    if let Ok(read) = &result {
        cache(&app, store, read.into()).await;
    }
    let read = close(app, result).await?;
    for note in &read.notes {
        eprintln!("Note: {note}");
    }
    Ok(read)
}
