//! The live side of cloud reads: one method per Telegram request type, with no
//! filtering or merging. [`crate::cloud`] builds on it, and tests replace it.

use crate::app::buttons::msg_id_i32;
use crate::app::sync::{media_info, peer_info, topic_from_reply};
use crate::app::App;
use crate::human_peer::user_full_name;
use crate::store::{Chat, Contact, Message, SenderFilter, Topic};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use grammers_client::media::Media;
use grammers_client::peer::{Peer, User};
use grammers_mtsender::{InvocationError, RpcError};
use grammers_session::types::{PeerId, PeerKind, PeerRef};
use grammers_session::Session;
use grammers_tl_types as tl;
use std::collections::HashSet;

/// Messages per request, the most Telegram returns.
const PAGE_SIZE: i32 = 100;
/// Topic ID of the General topic. Its messages carry no topic header.
pub(crate) const GENERAL_TOPIC: i32 = 1;

/// A chat as Telegram reports it now, with what is needed to read from it.
#[derive(Debug, Clone)]
pub(crate) struct CloudChat {
    pub chat: Chat,
    pub peer: PeerRef,
    /// True for channels this account can post in.
    pub can_post: bool,
}

/// One page of a chat, newest first. Telegram may ignore any of the filters
/// (it ignores `from` in private chats), so callers check every message.
#[derive(Debug, Clone, Default)]
pub(crate) struct ChatRequest<'a> {
    pub text: Option<&'a str>,
    pub from: Option<SenderFilter>,
    pub topic_id: Option<i32>,
    pub photos_only: bool,
    pub after: Option<DateTime<Utc>>,
    pub before: Option<DateTime<Utc>>,
    /// Only messages with a lower ID.
    pub before_id: Option<i32>,
}

#[derive(Debug, Default)]
pub(crate) struct ChatPage {
    pub messages: Vec<Message>,
    /// `before_id` of the next page; `None` at the end of the chat.
    pub next: Option<i32>,
}

/// One page of a text search over all chats.
#[derive(Debug, Clone)]
pub(crate) struct GlobalRequest<'a> {
    pub text: &'a str,
    pub photos_only: bool,
    pub after: Option<DateTime<Utc>>,
    pub before: Option<DateTime<Utc>>,
    pub cursor: Option<GlobalCursor>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct GlobalCursor {
    pub rate: i32,
    pub peer: tl::enums::InputPeer,
    pub message_id: i32,
}

#[derive(Debug, Default)]
pub(crate) struct GlobalPage {
    pub messages: Vec<Message>,
    /// The chats of `messages`. Their `archived` flag is not known.
    pub chats: Vec<Chat>,
    pub next: Option<GlobalCursor>,
}

pub(crate) trait Telegram {
    /// ID of the logged-in account.
    async fn self_id(&self) -> Result<i64>;
    /// Every open conversation, archived ones included.
    async fn dialogs(&self) -> Result<Vec<CloudChat>>;
    async fn chat(&self, chat_id: i64) -> Result<CloudChat>;
    /// ID of the peer with this username (no `@`).
    async fn username(&self, username: &str) -> Result<Option<i64>>;
    async fn chat_page(&self, chat: &CloudChat, request: &ChatRequest<'_>) -> Result<ChatPage>;
    async fn global_page(&self, request: &GlobalRequest<'_>) -> Result<GlobalPage>;
    async fn message(&self, chat: &CloudChat, message_id: i64) -> Result<Option<Message>>;
    /// Up to `limit` messages after `message_id`, oldest first.
    async fn messages_after(
        &self,
        chat: &CloudChat,
        message_id: i64,
        limit: usize,
    ) -> Result<Vec<Message>>;
    async fn contacts(&self) -> Result<Vec<Contact>>;
    async fn topics(&self, chat: &CloudChat) -> Result<Vec<Topic>>;
}

/// Telegram refused this one peer or request (for example a channel the
/// account was removed from). Other requests can still work.
pub(crate) fn is_refused(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<InvocationError>(),
        Some(InvocationError::Rpc(RpcError {
            code: 400 | 403,
            ..
        }))
    )
}

/// Seconds for a server-side date bound. Telegram's docs do not say whether
/// the bounds are inclusive, so they are widened by one second and the exact
/// comparison is left to the caller.
fn wide_after(after: Option<DateTime<Utc>>) -> i32 {
    after.map_or(0, |t| clamp_seconds(t.timestamp() - 1))
}

fn wide_before(before: Option<DateTime<Utc>>) -> i32 {
    before.map_or(0, |t| clamp_seconds(t.timestamp() + 2))
}

fn clamp_seconds(seconds: i64) -> i32 {
    // 0 means "no bound" to Telegram, so 1 is the lowest usable date.
    i32::try_from(seconds.max(1)).unwrap_or(i32::MAX)
}

fn media_filter(photos_only: bool) -> tl::enums::MessagesFilter {
    if photos_only {
        tl::enums::MessagesFilter::InputMessagesFilterPhotos
    } else {
        tl::enums::MessagesFilter::InputMessagesFilterEmpty
    }
}

fn timestamp(seconds: i32) -> DateTime<Utc> {
    DateTime::from_timestamp(i64::from(seconds), 0).unwrap_or_default()
}

fn message_peer(raw: &tl::enums::Message) -> Option<PeerId> {
    match raw {
        tl::enums::Message::Empty(_) => None,
        tl::enums::Message::Message(m) => Some(m.peer_id.clone().into()),
        tl::enums::Message::Service(m) => Some(m.peer_id.clone().into()),
    }
}

/// The stored form of a message, with the same field rules as `sync`.
/// `None` for the empty placeholder Telegram sends for deleted messages.
pub(crate) fn convert(raw: tl::enums::Message, is_forum: bool) -> Option<Message> {
    let peer = message_peer(&raw)?;
    let (id, out, from_id, date) = match &raw {
        tl::enums::Message::Empty(_) => return None,
        tl::enums::Message::Message(m) => (m.id, m.out, m.from_id.clone(), m.date),
        tl::enums::Message::Service(m) => (m.id, m.out, m.from_id.clone(), m.date),
    };
    let reply = match &raw {
        tl::enums::Message::Empty(_) => None,
        tl::enums::Message::Message(m) => m.reply_to.as_ref(),
        tl::enums::Message::Service(m) => m.reply_to.as_ref(),
    };
    let topic_id = match &raw {
        _ if !is_forum => None,
        // The message that opens a topic has the topic's ID and no header.
        tl::enums::Message::Service(m)
            if matches!(m.action, tl::enums::MessageAction::TopicCreate(_)) =>
        {
            Some(m.id)
        }
        _ => topic_from_reply(reply),
    };
    let reply_to_id = reply.and_then(|header| match header {
        tl::enums::MessageReplyHeader::Header(h) => h.reply_to_msg_id.map(i64::from),
        tl::enums::MessageReplyHeader::MessageReplyStoryHeader(_) => None,
    });
    // Private messages leave out `from_id`: the sender is the other person,
    // or this account (stored as 0, with `from_me` set).
    let sender_id = match from_id {
        Some(from) => PeerId::from(from).bare_id_unchecked(),
        None if peer.kind() == PeerKind::User && !out => peer.bare_id_unchecked(),
        None => 0,
    };
    let (text, edit_date, media) = match raw {
        tl::enums::Message::Message(m) => (m.message, m.edit_date, m.media),
        _ => (String::new(), None, None),
    };
    Some(Message {
        id: i64::from(id),
        chat_id: peer.bare_id_unchecked(),
        sender_id,
        ts: timestamp(date),
        edit_ts: edit_date.map(timestamp),
        from_me: out,
        text,
        media_type: media
            .and_then(Media::from_raw)
            .map(|media| media_info(&media).0),
        media_path: None,
        reply_to_id,
        topic_id,
        snippet: String::new(),
    })
}

struct RawMessages {
    messages: Vec<tl::enums::Message>,
    users: Vec<tl::enums::User>,
    chats: Vec<tl::enums::Chat>,
    next_rate: Option<i32>,
    total: Total,
}

/// How many matches there are over all pages.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Total {
    /// This response holds all of them.
    ThisPage,
    Exact(i32),
    /// Telegram only estimated the count, so it cannot end a read.
    Estimated,
}

impl Total {
    fn new(count: i32, inexact: bool) -> Self {
        if inexact {
            Self::Estimated
        } else {
            Self::Exact(count)
        }
    }
}

fn unpack(response: tl::enums::messages::Messages) -> Result<RawMessages> {
    use tl::enums::messages::Messages;
    Ok(match response {
        Messages::Messages(m) => RawMessages {
            messages: m.messages,
            users: m.users,
            chats: m.chats,
            next_rate: None,
            total: Total::ThisPage,
        },
        Messages::Slice(m) => RawMessages {
            messages: m.messages,
            users: m.users,
            chats: m.chats,
            next_rate: m.next_rate,
            total: Total::new(m.count, m.inexact),
        },
        Messages::ChannelMessages(m) => RawMessages {
            messages: m.messages,
            users: m.users,
            chats: m.chats,
            next_rate: None,
            total: Total::new(m.count, m.inexact),
        },
        Messages::NotModified(_) => {
            anyhow::bail!("Telegram answered \"not modified\" to a request without a hash")
        }
    })
}

impl RawMessages {
    /// Whether nothing follows this page. A short page is not proof of that,
    /// so later pages run until an empty one.
    fn is_last(&self, first_page: bool) -> bool {
        self.messages.is_empty()
            || match self.total {
                Total::ThisPage => true,
                Total::Exact(total) => first_page && self.messages.len() as i64 >= i64::from(total),
                Total::Estimated => false,
            }
    }
}

fn chat_from_peer(
    peer: &Peer,
    last_message_ts: Option<DateTime<Utc>>,
    archived: bool,
) -> (Chat, bool) {
    let (kind, name, username, is_forum, access_hash) = peer_info(peer);
    let can_post = match peer {
        Peer::Channel(c) => c.raw.creator || c.raw.admin_rights.is_some(),
        _ => false,
    };
    let chat = Chat {
        id: peer.id().bare_id_unchecked(),
        kind,
        name,
        username,
        last_message_ts,
        is_forum,
        last_sync_message_id: None,
        access_hash,
        archived,
    };
    (chat, can_post)
}

fn is_archived(dialog: &tl::enums::Dialog) -> bool {
    matches!(dialog, tl::enums::Dialog::Dialog(d) if d.folder_id == Some(1))
}

fn contact_from_user(user: &tl::enums::User) -> Option<Contact> {
    let tl::enums::User::User(u) = user else {
        return None;
    };
    let first_name = u.first_name.clone().unwrap_or_default();
    let last_name = u.last_name.clone().unwrap_or_default();
    Some(Contact {
        id: u.id,
        user_id: u.id,
        name: user_full_name(&first_name, &last_name),
        username: u.username.clone(),
        first_name,
        last_name,
        phone: u.phone.clone().unwrap_or_default(),
    })
}

impl App {
    fn raw_peers(&self, users: Vec<tl::enums::User>, chats: Vec<tl::enums::Chat>) -> Vec<Peer> {
        let client = &self.tg.client;
        users
            .into_iter()
            .map(|u| Peer::User(User::from_raw(client, u)))
            .chain(chats.into_iter().map(|c| Peer::from_raw(client, c)))
            .collect()
    }

    /// References the session holds for a bare ID. User, group and channel IDs
    /// overlap, so there can be more than one.
    async fn session_peers(&self, id: i64) -> Result<Vec<PeerRef>> {
        let mut found = Vec::new();
        for peer_id in [PeerId::user(id), PeerId::chat(id), PeerId::channel(id)]
            .into_iter()
            .flatten()
        {
            let info =
                self.tg.session.peer(peer_id).await.map_err(|e| {
                    anyhow::anyhow!("Failed to look up peer {id} in the session: {e}")
                })?;
            if let Some(auth) = info.and_then(|i| i.auth()) {
                found.push(PeerRef { id: peer_id, auth });
            }
        }
        Ok(found)
    }

    /// The peer behind a bare ID when the session leaves no doubt about it.
    async fn session_peer(&self, id: i64) -> Result<Option<PeerRef>> {
        let mut found = self.session_peers(id).await?;
        if found.len() > 1 {
            let kind = self.get_store().await?.get_chat(id).await?.map(|c| c.kind);
            found.retain(|p| match (kind.as_deref(), p.id.kind()) {
                (Some("user"), kind) => kind == PeerKind::User,
                (Some("channel"), kind) => kind == PeerKind::Channel,
                (Some("group"), kind) => kind != PeerKind::User,
                _ => true,
            });
        }
        Ok(if found.len() == 1 { found.pop() } else { None })
    }

    async fn peer_dialog(&self, peer: PeerRef) -> Result<CloudChat> {
        let request = tl::functions::messages::GetPeerDialogs {
            peers: vec![tl::types::InputDialogPeer { peer: peer.into() }.into()],
        };
        let tl::enums::messages::PeerDialogs::Dialogs(response) =
            self.tg.client.invoke(&request).await?;
        let last_message_ts = response
            .messages
            .into_iter()
            .filter(|m| message_peer(m) == Some(peer.id))
            .filter_map(|m| convert(m, false))
            .map(|m| m.ts)
            .max();
        let archived = response.dialogs.iter().any(is_archived);
        let live = self
            .raw_peers(response.users, response.chats)
            .into_iter()
            .find(|p| p.id() == peer.id)
            .with_context(|| {
                format!(
                    "Telegram returned no details for chat {}",
                    peer.id.bare_id_unchecked()
                )
            })?;
        let (chat, can_post) = chat_from_peer(&live, last_message_ts, archived);
        Ok(CloudChat {
            chat,
            peer,
            can_post,
        })
    }

    /// The sender for a server-side filter, or `None` to filter here instead.
    async fn input_sender(&self, from: SenderFilter) -> Result<Option<tl::enums::InputPeer>> {
        Ok(match from {
            SenderFilter::Me => Some(tl::enums::InputPeer::PeerSelf),
            SenderFilter::UserId(id) => match self.session_peers(id).await?.as_slice() {
                [one] => Some((*one).into()),
                _ => None,
            },
        })
    }
}

impl Telegram for App {
    async fn self_id(&self) -> Result<i64> {
        let me = self
            .tg
            .client
            .get_me()
            .await
            .context("Failed to read the logged-in account")?;
        Ok(me.id().bare_id_unchecked())
    }

    async fn dialogs(&self) -> Result<Vec<CloudChat>> {
        let mut found = Vec::new();
        let mut seen = HashSet::new();
        let mut dialogs = self.tg.client.iter_dialogs();
        while let Some(dialog) = dialogs
            .next()
            .await
            .context("Failed to fetch dialogs from Telegram")?
        {
            let peer = dialog.peer();
            if !seen.insert(peer.id()) {
                continue;
            }
            let last = dialog
                .last_message
                .as_ref()
                .map(|m| crate::tg::to_chrono(m.date()));
            let (chat, can_post) = chat_from_peer(peer, last, is_archived(&dialog.raw));
            found.push(CloudChat {
                chat,
                peer: crate::tg::peer_ref(peer).await?,
                can_post,
            });
        }
        for peer in self.fetch_archived_dialogs().await? {
            if !seen.insert(peer.id()) {
                continue;
            }
            let (chat, can_post) = chat_from_peer(&peer, None, true);
            found.push(CloudChat {
                chat,
                peer: crate::tg::peer_ref(&peer).await?,
                can_post,
            });
        }
        Ok(found)
    }

    async fn chat(&self, chat_id: i64) -> Result<CloudChat> {
        if let Some(peer) = self.session_peer(chat_id).await? {
            match self.peer_dialog(peer).await {
                Err(e) if is_refused(&e) => {
                    log::debug!("cached peer for chat {chat_id} was refused: {e:#}");
                }
                result => return result,
            }
        }
        let mut found = self.dialogs().await?;
        found.retain(|c| c.chat.id == chat_id);
        match found.len() {
            1 => Ok(found.remove(0)),
            0 => anyhow::bail!(
                "Chat {chat_id} is not in this account's chat list on Telegram. \
                 Check the ID, or pass an @username."
            ),
            _ => anyhow::bail!(
                "ID {chat_id} belongs to more than one chat. Pass an @username instead."
            ),
        }
    }

    async fn username(&self, username: &str) -> Result<Option<i64>> {
        let peer = self
            .tg
            .client
            .resolve_username(username)
            .await
            .with_context(|| format!("Failed to look up @{username}"))?;
        Ok(peer.map(|p| p.id().bare_id_unchecked()))
    }

    async fn chat_page(&self, chat: &CloudChat, request: &ChatRequest<'_>) -> Result<ChatPage> {
        let private = chat.peer.id.kind() == PeerKind::User;
        let from_id = match request.from {
            Some(from) if !private => self.input_sender(from).await?,
            _ => None,
        };
        let top_msg_id = request.topic_id.filter(|&t| t != GENERAL_TOPIC);
        let offset_id = request.before_id.unwrap_or(0);
        let search = request.text.is_some()
            || from_id.is_some()
            || top_msg_id.is_some()
            || request.photos_only;
        let response = if search {
            let search = tl::functions::messages::Search {
                peer: chat.peer.into(),
                q: request.text.unwrap_or_default().to_string(),
                from_id,
                saved_peer_id: None,
                saved_reaction: None,
                top_msg_id,
                filter: media_filter(request.photos_only),
                min_date: wide_after(request.after),
                max_date: wide_before(request.before),
                offset_id,
                add_offset: 0,
                limit: PAGE_SIZE,
                max_id: 0,
                min_id: 0,
                hash: 0,
            };
            self.tg.client.invoke(&search).await
        } else {
            let history = tl::functions::messages::GetHistory {
                peer: chat.peer.into(),
                offset_id,
                offset_date: match request.before_id {
                    None => wide_before(request.before),
                    Some(_) => 0,
                },
                add_offset: 0,
                limit: PAGE_SIZE,
                max_id: 0,
                min_id: 0,
                hash: 0,
            };
            self.tg.client.invoke(&history).await
        }
        .with_context(|| format!("Failed to read messages in chat {}", chat.chat.id))?;

        let raw = unpack(response)?;
        // With a date offset the total covers the whole chat, never less than
        // the page, so the first-page check stays valid.
        let next = if raw.is_last(request.before_id.is_none()) {
            None
        } else {
            raw.messages.last().map(tl::enums::Message::id)
        };
        Ok(ChatPage {
            messages: raw
                .messages
                .into_iter()
                .filter_map(|m| convert(m, chat.chat.is_forum))
                .collect(),
            next,
        })
    }

    async fn global_page(&self, request: &GlobalRequest<'_>) -> Result<GlobalPage> {
        let (offset_rate, offset_peer, offset_id) = match &request.cursor {
            Some(c) => (c.rate, c.peer.clone(), c.message_id),
            None => (0, tl::enums::InputPeer::Empty, 0),
        };
        let search = tl::functions::messages::SearchGlobal {
            folder_id: None,
            q: request.text.to_string(),
            filter: media_filter(request.photos_only),
            min_date: wide_after(request.after),
            max_date: wide_before(request.before),
            offset_rate,
            offset_peer,
            offset_id,
            limit: PAGE_SIZE,
            broadcasts_only: false,
            groups_only: false,
            users_only: false,
            community: None,
        };
        let response = self
            .tg
            .client
            .invoke(&search)
            .await
            .context("Failed to search messages on Telegram")?;
        let raw = unpack(response)?;
        let is_last = raw.is_last(request.cursor.is_none());
        let peers = self.raw_peers(raw.users, raw.chats);

        let mut next = None;
        if let (false, Some(last)) = (is_last, raw.messages.last()) {
            let last_peer = message_peer(last);
            let peer = match peers.iter().find(|p| Some(p.id()) == last_peer) {
                Some(peer) => crate::tg::peer_ref(peer).await?.into(),
                None => tl::enums::InputPeer::Empty,
            };
            let last_date = match last {
                tl::enums::Message::Empty(_) => 0,
                tl::enums::Message::Message(m) => m.date,
                tl::enums::Message::Service(m) => m.date,
            };
            next = Some(GlobalCursor {
                rate: raw.next_rate.unwrap_or(last_date),
                peer,
                message_id: last.id(),
            });
        }

        let chats: Vec<Chat> = {
            let used: HashSet<PeerId> = raw.messages.iter().filter_map(message_peer).collect();
            peers
                .iter()
                .filter(|p| used.contains(&p.id()))
                .map(|p| chat_from_peer(p, None, false).0)
                .collect()
        };
        let messages = raw
            .messages
            .into_iter()
            .filter_map(|m| {
                let chat_id = message_peer(&m)?.bare_id_unchecked();
                let is_forum = chats.iter().any(|c| c.id == chat_id && c.is_forum);
                convert(m, is_forum)
            })
            .collect();
        Ok(GlobalPage {
            messages,
            chats,
            next,
        })
    }

    async fn message(&self, chat: &CloudChat, message_id: i64) -> Result<Option<Message>> {
        let found = self.fetch_message(chat.peer, message_id).await?;
        Ok(found.and_then(|m| convert(m.raw, chat.chat.is_forum)))
    }

    async fn messages_after(
        &self,
        chat: &CloudChat,
        message_id: i64,
        limit: usize,
    ) -> Result<Vec<Message>> {
        let mut newer = self
            .tg
            .client
            .iter_messages(chat.peer)
            .reverse(true)
            .offset_id(msg_id_i32(message_id)?)
            .limit(limit);
        let mut found = Vec::new();
        while let Some(m) = newer
            .next()
            .await
            .with_context(|| format!("Failed to read messages in chat {}", chat.chat.id))?
        {
            found.extend(convert(m.raw, chat.chat.is_forum));
        }
        Ok(found)
    }

    async fn contacts(&self) -> Result<Vec<Contact>> {
        let response = self
            .tg
            .client
            .invoke(&tl::functions::contacts::GetContacts { hash: 0 })
            .await
            .context("Failed to fetch contacts from Telegram")?;
        match response {
            tl::enums::contacts::Contacts::Contacts(c) => {
                Ok(c.users.iter().filter_map(contact_from_user).collect())
            }
            tl::enums::contacts::Contacts::NotModified => {
                anyhow::bail!("Telegram answered \"not modified\" to a request without a hash")
            }
        }
    }

    async fn topics(&self, chat: &CloudChat) -> Result<Vec<Topic>> {
        self.fetch_topics(chat.peer, chat.chat.id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_exact_total_or_an_empty_page_ends_a_read() {
        let page = |count: usize, total| RawMessages {
            messages: (0..count)
                .map(|_| {
                    tl::enums::Message::Empty(tl::types::MessageEmpty {
                        id: 1,
                        peer_id: None,
                    })
                })
                .collect(),
            users: vec![],
            chats: vec![],
            next_rate: None,
            total,
        };
        assert!(page(2, Total::ThisPage).is_last(false));
        assert!(page(2, Total::new(2, false)).is_last(true));
        assert!(!page(2, Total::new(3, false)).is_last(true));
        assert!(!page(2, Total::new(2, false)).is_last(false));
        assert!(!page(2, Total::new(2, true)).is_last(true));
        assert!(page(0, Total::new(2, true)).is_last(false));
    }
}
