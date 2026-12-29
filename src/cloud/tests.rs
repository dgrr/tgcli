//! Cloud reads against an in-memory Telegram. Nothing here opens a connection.

use super::telegram::{convert, ChatPage, GlobalCursor, GlobalPage};
use super::*;
use chrono::{DateTime, Utc};
use grammers_mtsender::{InvocationError, RpcError};
use grammers_session::types::{PeerAuth, PeerId, PeerRef};
use grammers_tl_types as tl;
use std::cell::{Cell, RefCell};

const ME: i64 = 1;
const ALICE: i64 = 10;
const TEAM: i64 = 20;
const NEWS: i64 = 30;
const FORUM: i64 = 40;

/// Serves canned data in pages of `page_size`. Like the real server it only
/// applies the text query and the paging offset, so every other filter must
/// come from the code under test.
struct MockTelegram {
    dialogs: Vec<CloudChat>,
    messages: Vec<Message>,
    contacts: Vec<Contact>,
    topics: Vec<Topic>,
    page_size: usize,
    refused: Option<i64>,
    offline: Cell<bool>,
    /// Chat of every page request, 0 for global ones.
    requests: RefCell<Vec<i64>>,
}

fn at(minute: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_760_000_000 + minute * 60, 0).expect("valid test date")
}

fn message(chat_id: i64, id: i64, minute: i64, sender_id: i64, text: &str) -> Message {
    Message {
        id,
        chat_id,
        sender_id,
        ts: at(minute),
        edit_ts: None,
        from_me: sender_id == 0,
        text: text.to_string(),
        media_type: None,
        media_path: None,
        reply_to_id: None,
        topic_id: None,
        snippet: String::new(),
    }
}

fn chat(id: i64, kind: &str, name: &str) -> CloudChat {
    let peer_id = match kind {
        "user" => PeerId::user(id),
        _ => PeerId::channel(id),
    };
    CloudChat {
        chat: Chat {
            id,
            kind: kind.to_string(),
            name: name.to_string(),
            username: None,
            last_message_ts: None,
            is_forum: id == FORUM,
            last_sync_message_id: None,
            access_hash: Some(id),
            archived: false,
        },
        peer: PeerRef {
            id: peer_id.expect("valid test ID"),
            auth: PeerAuth::default(),
        },
        can_post: false,
    }
}

impl MockTelegram {
    fn new(messages: Vec<Message>) -> Self {
        let mut dialogs = vec![
            chat(ALICE, "user", "Alice"),
            chat(TEAM, "group", "Team"),
            chat(NEWS, "channel", "News"),
            chat(FORUM, "group", "Forum"),
        ];
        for d in &mut dialogs {
            d.chat.last_message_ts = messages
                .iter()
                .filter(|m| m.chat_id == d.chat.id)
                .map(|m| m.ts)
                .max();
        }
        // Chats without messages would otherwise always be scanned.
        dialogs.retain(|d| d.chat.last_message_ts.is_some());
        Self {
            dialogs,
            messages,
            contacts: Vec::new(),
            topics: Vec::new(),
            page_size: 2,
            refused: None,
            offline: Cell::new(false),
            requests: RefCell::default(),
        }
    }

    fn request(&self, chat_id: i64) -> Result<()> {
        self.requests.borrow_mut().push(chat_id);
        if self.offline.get() {
            return Err(InvocationError::Dropped("offline")).context("Failed to read messages");
        }
        if self.refused == Some(chat_id) {
            let error = InvocationError::Rpc(RpcError {
                code: 400,
                name: "CHANNEL_PRIVATE".into(),
                value: None,
                caused_by: None,
            });
            return Err(error).context("Failed to read messages");
        }
        Ok(())
    }

    /// Matching messages newest first, starting below `skip`.
    fn matching(&self, chat_id: Option<i64>, text: Option<&str>) -> Vec<Message> {
        let mut found: Vec<Message> = self
            .messages
            .iter()
            .filter(|m| chat_id.is_none_or(|id| id == m.chat_id))
            .filter(|m| text.is_none_or(|t| m.text.contains(t)))
            .cloned()
            .collect();
        sort_newest_first(&mut found);
        found
    }
}

impl Telegram for MockTelegram {
    async fn self_id(&self) -> Result<i64> {
        Ok(ME)
    }

    async fn dialogs(&self) -> Result<Vec<CloudChat>> {
        Ok(self.dialogs.clone())
    }

    async fn chat(&self, chat_id: i64) -> Result<CloudChat> {
        self.dialogs
            .iter()
            .find(|c| c.chat.id == chat_id)
            .cloned()
            .context("no such chat")
    }

    async fn username(&self, username: &str) -> Result<Option<i64>> {
        Ok((username == "alice").then_some(ALICE))
    }

    async fn chat_page(&self, chat: &CloudChat, request: &ChatRequest<'_>) -> Result<ChatPage> {
        self.request(chat.chat.id)?;
        let mut messages = self.matching(Some(chat.chat.id), request.text);
        messages.retain(|m| request.before_id.is_none_or(|id| m.id < i64::from(id)));
        let more = messages.len() > self.page_size;
        messages.truncate(self.page_size);
        let next = messages.last().filter(|_| more).map(|m| m.id as i32);
        Ok(ChatPage { messages, next })
    }

    async fn global_page(&self, request: &GlobalRequest<'_>) -> Result<GlobalPage> {
        self.request(0)?;
        let start = request.cursor.as_ref().map_or(0, |c| c.rate as usize);
        let all = self.matching(None, Some(request.text));
        let end = (start + self.page_size).min(all.len());
        Ok(GlobalPage {
            messages: all[start..end].to_vec(),
            chats: self.dialogs.iter().map(|c| c.chat.clone()).collect(),
            next: (end < all.len()).then_some(GlobalCursor {
                rate: end as i32,
                peer: tl::enums::InputPeer::Empty,
                message_id: 0,
            }),
        })
    }

    async fn message(&self, chat: &CloudChat, message_id: i64) -> Result<Option<Message>> {
        let mut found = self.matching(Some(chat.chat.id), None);
        found.retain(|m| m.id == message_id);
        Ok(found.pop())
    }

    async fn messages_after(
        &self,
        chat: &CloudChat,
        message_id: i64,
        limit: usize,
    ) -> Result<Vec<Message>> {
        let mut found = self.matching(Some(chat.chat.id), None);
        found.retain(|m| m.id > message_id);
        found.reverse();
        found.truncate(limit);
        Ok(found)
    }

    async fn contacts(&self) -> Result<Vec<Contact>> {
        Ok(self.contacts.clone())
    }

    async fn topics(&self, _chat: &CloudChat) -> Result<Vec<Topic>> {
        Ok(self.topics.clone())
    }
}

fn params(limit: i64) -> SearchMessagesParams {
    SearchMessagesParams {
        query: None,
        chat_id: None,
        topic_id: None,
        from: None,
        limit,
        media_type: None,
        after: None,
        before: None,
        ignore_chats: vec![],
        ignore_channels: false,
    }
}

fn ids(read: &MessageRead) -> Vec<(i64, i64)> {
    read.messages.iter().map(|m| (m.chat_id, m.id)).collect()
}

fn sample() -> Vec<Message> {
    let mut photo = message(TEAM, 3, 30, 7, "invoice photo");
    photo.media_type = Some("photo".into());
    vec![
        message(ALICE, 1, 10, ALICE, "invoice one"),
        message(ALICE, 2, 40, 0, "invoice two"),
        message(TEAM, 1, 5, 7, "old invoice"),
        message(TEAM, 2, 20, 0, "lunch"),
        photo,
        message(NEWS, 9, 50, 0, "invoice news"),
    ]
}

#[tokio::test]
async fn global_search_applies_every_filter() -> Result<()> {
    let tg = MockTelegram::new(sample());
    let search = |change: &dyn Fn(&mut SearchMessagesParams)| {
        let mut p = params(10);
        p.query = Some(" invoice ".into());
        change(&mut p);
        p
    };
    let cases = [
        (
            "no filter",
            search(&|_| {}),
            vec![(NEWS, 9), (ALICE, 2), (TEAM, 3), (ALICE, 1), (TEAM, 1)],
        ),
        (
            "from me",
            search(&|p| {
                p.from = Some(SenderFilter::Me);
                p.ignore_channels = true;
            }),
            vec![(ALICE, 2)],
        ),
        (
            "from my own ID",
            search(&|p| {
                p.from = Some(SenderFilter::UserId(ME));
                p.ignore_chats = vec![NEWS];
            }),
            vec![(ALICE, 2)],
        ),
        (
            "from a user",
            search(&|p| p.from = Some(SenderFilter::UserId(7))),
            vec![(TEAM, 3), (TEAM, 1)],
        ),
        (
            "photos",
            search(&|p| p.media_type = Some("photo".into())),
            vec![(TEAM, 3)],
        ),
        (
            "any media",
            search(&|p| p.media_type = Some(ANY_MEDIA.into())),
            vec![(TEAM, 3)],
        ),
        (
            "dates: inclusive start, exclusive end",
            search(&|p| {
                p.after = Some(at(10));
                p.before = Some(at(40));
            }),
            vec![(TEAM, 3), (ALICE, 1)],
        ),
        (
            "limit after filtering",
            search(&|p| {
                p.from = Some(SenderFilter::UserId(7));
                p.limit = 1;
            }),
            vec![(TEAM, 3)],
        ),
        (
            "one chat",
            search(&|p| p.chat_id = Some(TEAM)),
            vec![(TEAM, 3), (TEAM, 1)],
        ),
        (
            "one chat that is also ignored",
            search(&|p| {
                p.chat_id = Some(TEAM);
                p.ignore_chats = vec![TEAM];
            }),
            vec![],
        ),
    ];
    for (name, p, expected) in cases {
        let read = read_messages(&tg, &p).await?;
        assert_eq!(ids(&read), expected, "{name}");
        assert!(read.notes.is_empty(), "{name}: {:?}", read.notes);
    }
    Ok(())
}

#[tokio::test]
async fn cloud_and_local_reads_agree_on_filters() -> Result<()> {
    let tg = MockTelegram::new(sample());
    let dir = tempfile::tempdir()?;
    let store = Store::open(&dir.path().to_string_lossy()).await?;
    let everything = read_messages(&tg, &params(100)).await?;
    try_cache(&tg, &store, (&everything).into()).await?;

    let changes: [&dyn Fn(&mut SearchMessagesParams); 6] = [
        &|_| {},
        &|p| p.ignore_channels = true,
        &|p| p.ignore_chats = vec![ALICE, NEWS],
        &|p| p.from = Some(SenderFilter::UserId(7)),
        &|p| p.media_type = Some("photo".into()),
        &|p| {
            p.after = Some(at(10));
            p.before = Some(at(40));
        },
    ];
    for (i, change) in changes.iter().enumerate() {
        let (mut cloud, mut local) = (params(100), params(100));
        change(&mut cloud);
        change(&mut local);
        let live = read_messages(&tg, &cloud).await?;
        let cached: Vec<(i64, i64)> = store
            .search_messages(local)
            .await?
            .iter()
            .map(|m| (m.chat_id, m.id))
            .collect();
        assert_eq!(ids(&live), cached, "case {i}");
    }

    // `messages list` leaves out a message exactly at its lower bound.
    let list = || crate::store::ListMessagesParams {
        chat_id: Some(ALICE),
        topic_id: None,
        limit: 10,
        after: Some(at(10)),
        before: None,
        ignore_chats: vec![],
        ignore_channels: false,
    };
    let live = read_messages(&tg, &SearchMessagesParams::from_list(list())).await?;
    assert_eq!(ids(&live), [(ALICE, 2)]);
    assert_eq!(store.list_messages(list()).await?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn list_across_chats_is_newest_first_and_skips_old_chats() -> Result<()> {
    let mut messages = sample();
    messages.extend((100..140).map(|id| message(FORUM, id, id - 1000, 7, "ancient")));
    let tg = MockTelegram::new(messages);
    let read = read_messages(&tg, &params(3)).await?;
    assert_eq!(ids(&read), [(NEWS, 9), (ALICE, 2), (TEAM, 3)]);
    assert!(read.notes.is_empty());
    assert!(
        !tg.requests.borrow().contains(&FORUM),
        "the forum's newest message is older than the results"
    );
    Ok(())
}

#[tokio::test]
async fn from_me_without_query_skips_channels_the_user_cannot_post_in() -> Result<()> {
    let mut tg = MockTelegram::new(sample());
    let mut p = params(10);
    p.from = Some(SenderFilter::Me);
    let read = read_messages(&tg, &p).await?;
    assert_eq!(ids(&read), [(ALICE, 2), (TEAM, 2)]);
    assert!(!tg.requests.borrow().contains(&NEWS));

    for d in &mut tg.dialogs {
        d.can_post = d.chat.id == NEWS;
    }
    let read = read_messages(&tg, &p).await?;
    assert_eq!(ids(&read), [(NEWS, 9), (ALICE, 2), (TEAM, 2)]);
    Ok(())
}

#[tokio::test]
async fn a_read_that_hits_the_request_limit_says_so() -> Result<()> {
    let busy = (1..=1000)
        .map(|id| message(TEAM, id, id, 7, "chatter"))
        .collect();
    let tg = MockTelegram::new(busy);
    let mut p = params(5);
    p.from = Some(SenderFilter::Me);
    for query in [None, Some("chatter".to_string())] {
        for chat_id in [None, Some(TEAM)] {
            p.query = query.clone();
            p.chat_id = chat_id;
            tg.requests.borrow_mut().clear();
            let read = read_messages(&tg, &p).await?;
            assert!(read.messages.is_empty());
            assert!(read.notes[0].starts_with("Incomplete"), "{:?}", read.notes);
            assert_eq!(tg.requests.borrow().len(), EXTRA_REQUESTS);
        }
    }
    // Export has no such limit.
    p.query = None;
    p.chat_id = Some(TEAM);
    let read = read_all_messages(&tg, &p).await?;
    assert!(read.notes.is_empty());
    Ok(())
}

#[tokio::test]
async fn refused_chats_are_reported_and_other_errors_fail_the_read() -> Result<()> {
    let mut tg = MockTelegram::new(sample());
    tg.refused = Some(TEAM);
    let read = read_messages(&tg, &params(10)).await?;
    assert_eq!(ids(&read), [(NEWS, 9), (ALICE, 2), (ALICE, 1)]);
    assert!(read.notes[0].contains("Team (20)"), "{:?}", read.notes);
    assert!(read.notes[0].contains("CHANNEL_PRIVATE"));

    let mut one_chat = params(10);
    one_chat.chat_id = Some(TEAM);
    assert!(read_messages(&tg, &one_chat).await.is_err());

    tg.offline.set(true);
    assert!(read_messages(&tg, &params(10)).await.is_err());
    Ok(())
}

#[tokio::test]
async fn filters_the_cloud_cannot_honour_are_errors() {
    let tg = MockTelegram::new(sample());
    let mut topic_without_chat = params(10);
    topic_without_chat.topic_id = Some(5);
    let mut topic_outside_forum = params(10);
    topic_outside_forum.topic_id = Some(5);
    topic_outside_forum.chat_id = Some(TEAM);
    let mut unknown_type = params(10);
    unknown_type.media_type = Some("hologram".into());
    for (p, expected) in [
        (topic_without_chat, "needs a chat"),
        (topic_outside_forum, "not a forum"),
        (unknown_type, "unknown media type"),
        (params(-1), "limit must be 0 or more"),
    ] {
        let error = read_messages(&tg, &p).await.expect_err(expected);
        assert!(error.to_string().contains(expected), "{error}");
    }
    assert!(tg.requests.borrow().is_empty());
}

#[tokio::test]
async fn topic_filter_covers_the_general_topic() -> Result<()> {
    let mut in_topic = message(FORUM, 2, 2, 7, "release");
    in_topic.topic_id = Some(5);
    let tg = MockTelegram::new(vec![message(FORUM, 1, 1, 7, "general"), in_topic]);
    for (topic, expected) in [(5, (FORUM, 2)), (GENERAL_TOPIC, (FORUM, 1))] {
        let mut p = params(10);
        p.chat_id = Some(FORUM);
        p.topic_id = Some(topic);
        assert_eq!(ids(&read_messages(&tg, &p).await?), [expected]);
    }
    Ok(())
}

#[tokio::test]
async fn context_is_in_order_across_pages() -> Result<()> {
    let messages = (1..=9).map(|id| message(TEAM, id, id, 7, "x")).collect();
    let tg = MockTelegram::new(messages);
    let read = read_context(&tg, TEAM, 6, 3, 2).await?;
    let got: Vec<i64> = read.messages.iter().map(|m| m.id).collect();
    assert_eq!(got, [3, 4, 5, 6, 7, 8]);
    assert!(read_context(&tg, TEAM, 99, 1, 1).await.is_err());
    Ok(())
}

#[tokio::test]
async fn chats_and_contacts_are_filtered_and_sorted() -> Result<()> {
    let mut tg = MockTelegram::new(sample());
    tg.dialogs[1].chat.archived = true;
    let names = |chats: Vec<Chat>| chats.into_iter().map(|c| c.name).collect::<Vec<_>>();
    assert_eq!(
        names(list_chats(&tg, None, 10, None).await?),
        ["News", "Alice", "Team"]
    );
    assert_eq!(
        names(list_chats(&tg, None, 10, Some(true)).await?),
        ["Team"]
    );
    assert_eq!(
        names(list_chats(&tg, Some("ALI"), 10, Some(false)).await?),
        ["Alice"]
    );

    tg.contacts = [(ALICE, "Alice"), (11, "Aaron"), (12, "Zoe")]
        .map(|(id, name)| Contact {
            id,
            user_id: id,
            name: name.into(),
            username: None,
            first_name: name.into(),
            last_name: String::new(),
            phone: String::new(),
        })
        .to_vec();
    let found = list_contacts(&tg, Some("a"), Some(1)).await?;
    assert_eq!(found[0].name, "Aaron");
    assert_eq!(found.len(), 1);
    assert_eq!(show_contact(&tg, 12).await?.name, "Zoe");
    assert!(show_contact(&tg, 13).await.is_err());
    Ok(())
}

#[tokio::test]
async fn cache_keeps_sync_state_and_refuses_another_account() -> Result<()> {
    let tg = MockTelegram::new(sample());
    let dir = tempfile::tempdir()?;
    let store = Store::open(&dir.path().to_string_lossy()).await?;
    store
        .upsert_chat(TEAM, "group", "Team", None, None, false, Some(20), true)
        .await?;
    store.update_last_sync_message_id(TEAM, 2).await?;

    let mut p = params(10);
    p.query = Some("invoice".into());
    let read = read_messages(&tg, &p).await?;
    try_cache(&tg, &store, (&read).into()).await?;

    let team = store.get_chat(TEAM).await?.context("Team is stored")?;
    assert!(team.archived, "a search does not know the archived flag");
    assert_eq!(team.last_sync_message_id, Some(2));
    assert_eq!(store.get_oldest_message_id(TEAM, None).await?, None);
    let offline = SearchMessagesParams {
        ignore_channels: true,
        ..params(10)
    };
    assert_eq!(store.search_messages(offline).await?.len(), 4);

    let other = tempfile::tempdir()?;
    let other = Store::open(&other.path().to_string_lossy()).await?;
    assert!(other.claim_account(ME + 1).await?);
    other
        .upsert_chat(99, "user", "Bob", None, None, false, None, false)
        .await?;
    assert!(try_cache(&tg, &other, (&read).into()).await.is_err());
    assert_eq!(other.count_messages().await?, 0);
    Ok(())
}

#[test]
fn source_defaults_to_cloud_and_rejects_contradictions() -> Result<()> {
    assert_eq!(Source::pick(None, false, "--global")?, Source::Cloud);
    assert_eq!(Source::pick(None, true, "--global")?, Source::Cloud);
    assert_eq!(
        Source::pick(Some(Source::Local), false, "--global")?,
        Source::Local
    );
    assert!(Source::pick(Some(Source::Local), true, "--global").is_err());
    Ok(())
}

#[test]
fn service_messages_convert_with_sender_and_topic() {
    let service = |out: bool, peer: tl::enums::Peer| {
        tl::enums::Message::Service(tl::types::MessageService {
            out,
            mentioned: false,
            media_unread: false,
            reactions_are_possible: false,
            silent: false,
            post: false,
            legacy: false,
            id: 5,
            from_id: None,
            peer_id: peer,
            saved_peer_id: None,
            reply_to: None,
            date: 1_760_000_000,
            action: tl::enums::MessageAction::TopicCreate(tl::types::MessageActionTopicCreate {
                title_missing: false,
                title: "Releases".into(),
                icon_color: 0,
                icon_emoji_id: None,
            }),
            reactions: None,
            ttl_period: None,
        })
    };
    let user = tl::enums::Peer::User(tl::types::PeerUser { user_id: ALICE });
    let group = tl::enums::Peer::Channel(tl::types::PeerChannel { channel_id: FORUM });

    let incoming = convert(service(false, user.clone()), false).expect("not empty");
    assert_eq!((incoming.chat_id, incoming.sender_id), (ALICE, ALICE));
    let outgoing = convert(service(true, user), false).expect("not empty");
    assert_eq!((outgoing.sender_id, outgoing.from_me), (0, true));
    let created = convert(service(false, group), true).expect("not empty");
    assert_eq!((created.chat_id, created.topic_id), (FORUM, Some(5)));

    let empty = tl::enums::Message::Empty(tl::types::MessageEmpty {
        id: 5,
        peer_id: None,
    });
    assert!(convert(empty, false).is_none());
}

#[tokio::test]
async fn names_resolve_on_telegram_without_a_synced_database() -> Result<()> {
    use crate::peer_args::resolve_live;

    let mut tg = MockTelegram::new(sample());
    let dir = tempfile::tempdir()?;
    let store = Store::open(&dir.path().to_string_lossy()).await?;
    let flag = "--chat";
    assert_eq!(resolve_live(&tg, &store, flag, "@alice").await?, ALICE);
    assert_eq!(resolve_live(&tg, &store, flag, "team").await?, TEAM);
    assert_eq!(resolve_live(&tg, &store, flag, "Team (20)").await?, TEAM);
    let wrong = resolve_live(&tg, &store, flag, "Team (10)").await;
    assert!(wrong.is_err_and(|e| e.to_string().contains("mismatch")));

    // A username that moved must not resolve to its old owner. A name known
    // only from an earlier sync still does.
    store
        .upsert_contact(77, Some("moved"), "Bob", "", "")
        .await?;
    assert!(resolve_live(&tg, &store, flag, "@moved").await.is_err());
    assert_eq!(resolve_live(&tg, &store, flag, "Bob").await?, 77);
    assert!(resolve_live(&tg, &store, flag, "Nobody").await.is_err());

    tg.dialogs.push(chat(21, "group", "Team"));
    let twice = resolve_live(&tg, &store, flag, "Team").await;
    assert!(twice.is_err_and(|e| e.to_string().contains("matches several")));
    Ok(())
}
