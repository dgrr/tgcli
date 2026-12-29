pub mod buttons;
pub mod send;
pub mod sync;

use crate::store::{Store, Topic};
use crate::tg::TgClient;
use crate::Cli;
use anyhow::{Context, Result};
use grammers_session::types::PeerRef;
use grammers_session::updates::UpdatesLike;
use grammers_tl_types as tl;
use tokio::sync::mpsc;

/// The session has no logged-in account. Maps to exit code 3.
#[derive(Debug)]
pub struct NotAuthenticated;

impl std::fmt::Display for NotAuthenticated {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "Not authenticated. Log in with `tgcli auth` in a terminal, or in steps: \
             `tgcli auth start --phone <PHONE>`, `tgcli auth code <CODE>`, `tgcli auth password`.",
        )
    }
}

impl std::error::Error for NotAuthenticated {}

pub struct App {
    pub tg: TgClient,
    pub store_dir: String,
    #[allow(dead_code)]
    pub json: bool,
    #[allow(dead_code)]
    pub updates_rx: Option<mpsc::Receiver<UpdatesLike>>,
}

impl App {
    /// Get a fresh Store instance with a new Database connection.
    /// The Database will be dropped when the Store goes out of scope.
    pub async fn get_store(&self) -> Result<Store> {
        Store::open(&self.store_dir).await
    }
    pub async fn new(cli: &Cli) -> Result<Self> {
        let mut app = Self::open(&cli.store_dir()).await?;
        app.json = cli.output.is_json();
        Ok(app)
    }

    /// Connect with the session in `store_dir`.
    pub(crate) async fn open(store_dir: &str) -> Result<Self> {
        let session_path = format!("{}/session.db", store_dir);
        // Without a session file nobody is logged in: no need to connect.
        if !std::path::Path::new(&session_path).exists() {
            return Err(NotAuthenticated.into());
        }
        create_private_dir(store_dir)?;

        let (tg, updates_rx) = TgClient::connect_with_updates(&session_path)
            .await
            .context("Failed to connect to Telegram")?;

        if !tg
            .client
            .is_authorized()
            .await
            .context("Failed to check authorization status")?
        {
            return Err(NotAuthenticated.into());
        }

        Ok(App {
            tg,
            store_dir: store_dir.to_string(),
            json: false,
            updates_rx: Some(updates_rx),
        })
    }

    /// Create App without requiring authorization (for auth command).
    pub async fn new_unauthed(cli: &Cli) -> Result<Self> {
        let store_dir = cli.store_dir();
        create_private_dir(&store_dir)?;

        let session_path = format!("{}/session.db", store_dir);

        let (tg, updates_rx) = TgClient::connect_with_updates(&session_path)
            .await
            .context("Failed to connect to Telegram")?;
        Ok(App {
            tg,
            store_dir,
            json: cli.output.is_json(),
            updates_rx: Some(updates_rx),
        })
    }

    /// Sync forum topics from Telegram for a given chat.
    /// Returns the number of topics synced.
    pub async fn sync_topics(&self, chat_id: i64) -> Result<usize> {
        let peer_ref = self.resolve_peer_ref_for_topics(chat_id).await?;
        let topics = self.fetch_topics(peer_ref, chat_id).await?;
        let store = self.get_store().await?;
        store.save_topics(&topics).await?;
        Ok(topics.len())
    }

    /// Every forum topic of a chat, read from Telegram.
    pub(crate) async fn fetch_topics(&self, peer: PeerRef, chat_id: i64) -> Result<Vec<Topic>> {
        const PAGE: i32 = 100;
        let mut topics: Vec<Topic> = Vec::new();
        let (mut offset_date, mut offset_id, mut offset_topic) = (0, 0, 0);
        loop {
            let request = tl::functions::messages::GetForumTopics {
                peer: peer.into(),
                q: None,
                offset_date,
                offset_id,
                offset_topic,
                limit: PAGE,
            };
            let tl::enums::messages::ForumTopics::Topics(page) =
                self.tg.client.invoke(&request).await.with_context(|| {
                    format!("Failed to fetch forum topics for chat {}", chat_id)
                })?;

            let known = topics.len();
            let mut last = None;
            for topic in page.topics {
                let tl::enums::ForumTopic::Topic(topic) = topic else {
                    continue; // deleted
                };
                last = Some((topic.id, topic.top_message));
                if topics.iter().any(|t| t.topic_id == topic.id) {
                    continue;
                }
                topics.push(Topic {
                    chat_id,
                    topic_id: topic.id,
                    name: topic.title,
                    icon_color: topic.icon_color,
                    icon_emoji: topic.icon_emoji_id.map(|id| id.to_string()),
                    unread_count: topic.unread_count,
                });
            }
            let Some((topic_id, top_message)) = last else {
                break;
            };
            if topics.len() == known || topics.len() as i64 >= i64::from(page.count) {
                break;
            }
            offset_topic = topic_id;
            offset_id = top_message;
            offset_date = page
                .messages
                .iter()
                .find_map(|m| match m {
                    tl::enums::Message::Message(m) if m.id == top_message => Some(m.date),
                    tl::enums::Message::Service(m) if m.id == top_message => Some(m.date),
                    _ => None,
                })
                .unwrap_or(0);
        }
        Ok(topics)
    }

    /// Resolve a chat ID to a PeerRef for topics API.
    async fn resolve_peer_ref_for_topics(&self, chat_id: i64) -> Result<PeerRef> {
        let mut dialogs = self.tg.client.iter_dialogs();
        while let Some(dialog) = dialogs.next().await.with_context(|| {
            format!("Failed to iterate dialogs while resolving chat {}", chat_id)
        })? {
            let peer = dialog.peer();
            if peer.id().bare_id_unchecked() == chat_id {
                return crate::tg::peer_ref(peer).await;
            }
        }
        anyhow::bail!(
            "Chat {} not found. Run `tgcli sync` to refresh your chat list.",
            chat_id
        );
    }

    /// Mark all forum topics in a chat as read.
    /// Returns the number of topics marked as read.
    pub async fn mark_read_all_topics(&self, chat_id: i64) -> Result<usize> {
        let peer_ref = self.resolve_peer_ref_for_topics(chat_id).await?;
        let input_peer: tl::enums::InputPeer = peer_ref.into();

        // First, fetch all topics
        let request = tl::functions::messages::GetForumTopics {
            peer: input_peer.clone(),
            q: None,
            offset_date: 0,
            offset_id: 0,
            offset_topic: 0,
            limit: 100,
        };

        let result = self
            .tg
            .client
            .invoke(&request)
            .await
            .with_context(|| format!("Failed to fetch forum topics for chat {}", chat_id))?;

        let topics = match result {
            tl::enums::messages::ForumTopics::Topics(t) => t.topics,
        };

        let mut count = 0;
        for topic_enum in topics {
            if let tl::enums::ForumTopic::Topic(topic) = topic_enum {
                // Mark this topic as read
                let read_request = tl::functions::messages::ReadDiscussion {
                    peer: input_peer.clone(),
                    msg_id: topic.id,
                    read_max_id: topic.top_message,
                };

                match self.tg.client.invoke(&read_request).await {
                    Ok(_) => {
                        count += 1;
                    }
                    Err(e) => {
                        log::warn!("Failed to mark topic {} as read: {}", topic.id, e);
                    }
                }
            }
        }

        Ok(count)
    }
}

/// Create the store directory and make it private (0700 on Unix): it holds
/// `session.db`, whose auth key gives full access to the account.
fn create_private_dir(dir: &str) -> Result<()> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("Failed to create store directory '{}'", dir))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("Failed to make store directory '{}' private", dir))?;
    }
    Ok(())
}
