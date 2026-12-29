use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::Path;
use turso::{Builder, Connection, Database, Row};

pub struct Store {
    db: Database, // Must keep Database alive - dropping it invalidates connections
    has_fts: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Chat {
    pub id: i64,
    pub kind: String,
    pub name: String,
    pub username: Option<String>,
    pub last_message_ts: Option<DateTime<Utc>>,
    #[serde(default)]
    pub is_forum: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_sync_message_id: Option<i64>,
    /// Peer access_hash for constructing InputPeer without session cache
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_hash: Option<i64>,
    /// Whether this chat is in the Archive folder
    #[serde(default)]
    pub archived: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Topic {
    pub chat_id: i64,
    pub topic_id: i32,
    pub name: String,
    pub icon_color: i32,
    pub icon_emoji: Option<String>,
    pub unread_count: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Contact {
    pub id: i64,
    pub user_id: i64,
    pub name: String,
    pub username: Option<String>,
    pub first_name: String,
    pub last_name: String,
    pub phone: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub id: i64,
    pub chat_id: i64,
    pub sender_id: i64,
    pub ts: DateTime<Utc>,
    pub edit_ts: Option<DateTime<Utc>>,
    pub from_me: bool,
    pub text: String,
    pub media_type: Option<String>,
    pub media_path: Option<String>,
    pub reply_to_id: Option<i64>,
    pub topic_id: Option<i32>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub snippet: String,
}

/// A chat or contact matched by username or name.
#[derive(Debug, Clone, Serialize)]
pub struct PeerMatch {
    pub id: i64,
    pub kind: String,
    pub name: String,
    pub username: Option<String>,
}

pub struct ListMessagesParams {
    pub chat_id: Option<i64>,
    pub topic_id: Option<i32>,
    pub limit: i64,
    pub after: Option<DateTime<Utc>>,
    pub before: Option<DateTime<Utc>>,
    pub ignore_chats: Vec<i64>,
    pub ignore_channels: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SenderFilter {
    Me,
    UserId(i64),
}

impl std::str::FromStr for SenderFilter {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        if s.eq_ignore_ascii_case("me") {
            Ok(Self::Me)
        } else {
            s.parse::<i64>().map(Self::UserId).map_err(|_| {
                format!(
                    "invalid sender `{s}`: expected a numeric ID, \"me\", @username or exact name"
                )
            })
        }
    }
}

pub struct SearchMessagesParams {
    pub query: Option<String>,
    pub chat_id: Option<i64>,
    pub topic_id: Option<i32>,
    pub from: Option<SenderFilter>,
    pub limit: i64,
    pub media_type: Option<String>,
    pub after: Option<DateTime<Utc>>,
    pub before: Option<DateTime<Utc>>,
    pub ignore_chats: Vec<i64>,
    pub ignore_channels: bool,
}

impl SearchMessagesParams {
    /// Bounds are inclusive below and exclusive above. `messages list` excludes
    /// its lower bound, and Telegram dates are whole seconds, so the next
    /// second is the same bound.
    pub fn from_list(p: ListMessagesParams) -> Self {
        Self {
            query: None,
            chat_id: p.chat_id,
            topic_id: p.topic_id,
            from: None,
            limit: p.limit,
            media_type: None,
            after: p
                .after
                .and_then(|t| DateTime::from_timestamp(t.timestamp() + 1, 0)),
            before: p.before,
            ignore_chats: p.ignore_chats,
            ignore_channels: p.ignore_channels,
        }
    }
}

/// `--media-type` value that matches any media. Plain `sync` stores it because it
/// does not record the exact type.
pub const ANY_MEDIA: &str = "media";

const UPSERT_MESSAGE_SQL: &str = "INSERT INTO messages (id, chat_id, sender_id, ts, edit_ts, from_me, text, media_type, media_path, reply_to_id, topic_id, from_cache)
     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
     ON CONFLICT(chat_id, id) DO UPDATE SET
        sender_id = excluded.sender_id,
        ts = excluded.ts,
        edit_ts = COALESCE(excluded.edit_ts, edit_ts),
        from_me = excluded.from_me,
        text = CASE WHEN excluded.text != '' THEN excluded.text ELSE text END,
        media_type = COALESCE(excluded.media_type, media_type),
        media_path = COALESCE(excluded.media_path, media_path),
        reply_to_id = COALESCE(excluded.reply_to_id, reply_to_id),
        topic_id = COALESCE(excluded.topic_id, topic_id),
        from_cache = CASE WHEN excluded.from_cache = 0 THEN 0 ELSE from_cache END";

pub struct UpsertMessageParams {
    pub id: i64,
    pub chat_id: i64,
    pub sender_id: i64,
    pub ts: DateTime<Utc>,
    pub edit_ts: Option<DateTime<Utc>>,
    pub from_me: bool,
    pub text: String,
    pub media_type: Option<String>,
    pub media_path: Option<String>,
    pub reply_to_id: Option<i64>,
    pub topic_id: Option<i32>,
}

impl Store {
    pub async fn open(store_dir: &str) -> Result<Self> {
        std::fs::create_dir_all(store_dir)?;
        let db_path = Path::new(store_dir).join("tgcli.db");
        let db_path_str = db_path.to_string_lossy();
        let db: Database = Builder::new_local(&db_path_str)
            .build()
            .await
            .context("Failed to open database")?;

        // Create a temporary connection for migrations and PRAGMAs
        let conn = db.connect().context("Failed to connect for migration")?;

        // PRAGMAs that set values return the new value, so use query and ignore results
        let _ = conn.query("PRAGMA journal_mode=WAL", ()).await;
        let _ = conn.query("PRAGMA busy_timeout=5000", ()).await;
        let _ = conn.query("PRAGMA synchronous=NORMAL", ()).await;
        let _ = conn.query("PRAGMA cache_size=-64000", ()).await;

        let mut store = Store { db, has_fts: false };
        store.migrate(&conn).await?;

        // Drop the migration connection immediately
        drop(conn);

        Ok(store)
    }

    /// Get a new connection for a single operation.
    /// Connection is dropped automatically when it goes out of scope.
    pub(crate) async fn get_conn(&self) -> Result<Connection> {
        self.db.connect().context("Failed to create connection")
    }

    async fn migrate(&mut self, conn: &Connection) -> Result<()> {
        // Create tables one at a time (turso execute doesn't support multiple statements)
        conn.execute(
            "CREATE TABLE IF NOT EXISTS chats (
                id INTEGER PRIMARY KEY,
                kind TEXT NOT NULL DEFAULT 'user',
                name TEXT NOT NULL DEFAULT '',
                username TEXT,
                last_message_ts TEXT,
                is_forum INTEGER DEFAULT 0,
                last_sync_message_id INTEGER,
                access_hash INTEGER,
                archived INTEGER DEFAULT 0
            )",
            (),
        )
        .await
        .context("Failed to create chats table")?;

        conn.execute(
            "CREATE TABLE IF NOT EXISTS contacts (
                user_id INTEGER PRIMARY KEY,
                username TEXT,
                first_name TEXT NOT NULL DEFAULT '',
                last_name TEXT NOT NULL DEFAULT '',
                phone TEXT NOT NULL DEFAULT ''
            )",
            (),
        )
        .await
        .context("Failed to create contacts table")?;

        conn.execute(
            "CREATE TABLE IF NOT EXISTS messages (
                id INTEGER NOT NULL,
                chat_id INTEGER NOT NULL,
                sender_id INTEGER NOT NULL DEFAULT 0,
                ts TEXT NOT NULL,
                edit_ts TEXT,
                from_me INTEGER NOT NULL DEFAULT 0,
                text TEXT NOT NULL DEFAULT '',
                media_type TEXT,
                media_path TEXT,
                reply_to_id INTEGER,
                topic_id INTEGER,
                from_cache INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (chat_id, id)
            )",
            (),
        )
        .await
        .context("Failed to create messages table")?;

        // Telegram account whose live results this database caches.
        conn.execute(
            "CREATE TABLE IF NOT EXISTS cache_account (user_id INTEGER NOT NULL)",
            (),
        )
        .await
        .context("Failed to create cache_account table")?;

        // Create topics table for forum groups
        conn.execute(
            "CREATE TABLE IF NOT EXISTS topics (
                chat_id INTEGER NOT NULL,
                topic_id INTEGER NOT NULL,
                name TEXT NOT NULL DEFAULT '',
                icon_color INTEGER NOT NULL DEFAULT 0,
                icon_emoji TEXT,
                unread_count INTEGER DEFAULT 0,
                PRIMARY KEY (chat_id, topic_id)
            )",
            (),
        )
        .await
        .context("Failed to create topics table")?;

        // Add media_path column if it doesn't exist (migration for existing DBs)
        let _ = conn
            .execute("ALTER TABLE messages ADD COLUMN media_path TEXT", ())
            .await;

        // Add is_forum column if it doesn't exist (migration for existing DBs)
        let _ = conn
            .execute(
                "ALTER TABLE chats ADD COLUMN is_forum INTEGER DEFAULT 0",
                (),
            )
            .await;

        // Ensure any NULL is_forum values are set to 0 (migration for existing DBs)
        let _ = conn
            .execute("UPDATE chats SET is_forum = 0 WHERE is_forum IS NULL", ())
            .await;

        // Add topic_id column if it doesn't exist (migration for existing DBs)
        let _ = conn
            .execute("ALTER TABLE messages ADD COLUMN topic_id INTEGER", ())
            .await;

        // Add from_cache column if it doesn't exist (migration for existing DBs).
        // Rows from live reads are scattered, so `messages fetch` must not take
        // one as the oldest message of a contiguous history.
        let _ = conn
            .execute(
                "ALTER TABLE messages ADD COLUMN from_cache INTEGER NOT NULL DEFAULT 0",
                (),
            )
            .await;

        // Add last_sync_message_id column if it doesn't exist (migration for existing DBs)
        let _ = conn
            .execute(
                "ALTER TABLE chats ADD COLUMN last_sync_message_id INTEGER",
                (),
            )
            .await;

        // Add access_hash column if it doesn't exist (migration for local-only sync)
        let _ = conn
            .execute("ALTER TABLE chats ADD COLUMN access_hash INTEGER", ())
            .await;

        // Add unread_count column to topics if it doesn't exist (migration for existing DBs)
        let _ = conn
            .execute(
                "ALTER TABLE topics ADD COLUMN unread_count INTEGER DEFAULT 0",
                (),
            )
            .await;

        // Add archived column to chats if it doesn't exist (migration for existing DBs)
        let _ = conn
            .execute(
                "ALTER TABLE chats ADD COLUMN archived INTEGER DEFAULT 0",
                (),
            )
            .await;

        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_messages_chat_ts ON messages(chat_id, ts)",
            (),
        )
        .await?;
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_messages_ts ON messages(ts)",
            (),
        )
        .await?;
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_messages_sender ON messages(sender_id)",
            (),
        )
        .await?;

        // Try to create FTS5 table
        let fts_result = conn
            .execute(
                "CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
                text,
                content='messages',
                content_rowid='rowid'
            )",
                (),
            )
            .await;

        if fts_result.is_err() {
            self.has_fts = false;
            log::warn!("FTS5 not available, search will use LIKE fallback");
            return Ok(());
        }

        // Create triggers for FTS
        let trigger1 = conn
            .execute(
                "CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN
                INSERT INTO messages_fts(rowid, text) VALUES (new.rowid, new.text);
            END",
                (),
            )
            .await;

        let trigger2 = conn.execute(
            "CREATE TRIGGER IF NOT EXISTS messages_ad AFTER DELETE ON messages BEGIN
                INSERT INTO messages_fts(messages_fts, rowid, text) VALUES('delete', old.rowid, old.text);
            END",
            (),
        )
        .await;

        let trigger3 = conn.execute(
            "CREATE TRIGGER IF NOT EXISTS messages_au AFTER UPDATE ON messages BEGIN
                INSERT INTO messages_fts(messages_fts, rowid, text) VALUES('delete', old.rowid, old.text);
                INSERT INTO messages_fts(rowid, text) VALUES (new.rowid, new.text);
            END",
            (),
        )
        .await;

        // All FTS setup succeeded
        self.has_fts = trigger1.is_ok() && trigger2.is_ok() && trigger3.is_ok();
        if !self.has_fts {
            log::warn!("FTS5 triggers failed, search will use LIKE fallback");
            return Ok(());
        }

        // Check if FTS index needs to be populated from existing messages
        let msg_count: i64 = {
            let mut rows = conn.query("SELECT COUNT(*) FROM messages", ()).await?;
            rows.next()
                .await?
                .map(|r| r.get(0).unwrap_or(0))
                .unwrap_or(0)
        };
        let fts_count: i64 = {
            let mut rows = conn.query("SELECT COUNT(*) FROM messages_fts", ()).await?;
            rows.next()
                .await?
                .map(|r| r.get(0).unwrap_or(0))
                .unwrap_or(0)
        };

        if msg_count > 0 && fts_count < msg_count {
            log::info!(
                "FTS5 index incomplete ({} vs {} messages), rebuilding...",
                fts_count,
                msg_count
            );
            // Rebuild the entire FTS index from scratch
            let _ = conn.execute("DELETE FROM messages_fts", ()).await;
            let rebuild_result = conn
                .execute(
                    "INSERT INTO messages_fts(rowid, text) SELECT rowid, text FROM messages",
                    (),
                )
                .await;
            if let Err(e) = rebuild_result {
                log::warn!("Failed to populate FTS5 index: {}", e);
            } else {
                log::info!("FTS5 index rebuilt successfully");
            }
        }

        Ok(())
    }

    pub fn has_fts(&self) -> bool {
        self.has_fts
    }

    // --- Chats ---

    #[allow(clippy::too_many_arguments)]
    pub async fn upsert_chat(
        &self,
        id: i64,
        kind: &str,
        name: &str,
        username: Option<&str>,
        last_message_ts: Option<DateTime<Utc>>,
        is_forum: bool,
        access_hash: Option<i64>,
        archived: bool,
    ) -> Result<()> {
        let ts_str = last_message_ts.map(|t| t.to_rfc3339());
        let is_forum_int = is_forum as i64;
        let archived_int = archived as i64;

        let conn = self.get_conn().await?;
        conn.execute(
            "INSERT INTO chats (id, kind, name, username, last_message_ts, is_forum, access_hash, archived)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(id) DO UPDATE SET
                kind = COALESCE(excluded.kind, kind),
                name = CASE WHEN excluded.name != '' THEN excluded.name ELSE name END,
                username = COALESCE(excluded.username, username),
                last_message_ts = CASE WHEN excluded.last_message_ts IS NOT NULL AND (excluded.last_message_ts > last_message_ts OR last_message_ts IS NULL)
                    THEN excluded.last_message_ts ELSE last_message_ts END,
                is_forum = CASE WHEN excluded.is_forum = 1 THEN 1 ELSE is_forum END,
                access_hash = COALESCE(excluded.access_hash, access_hash),
                archived = excluded.archived",
            (id, kind, name, username, ts_str.as_deref(), is_forum_int, access_hash, archived_int),
        )
        .await?;
        Ok(())
    }

    /// Move a known chat's `last_message_ts` forward after we sent to it.
    ///
    /// Leaves kind, name and the archived flag alone, so sending to a group
    /// does not turn it into a user chat. Unknown chats are left for sync.
    pub async fn touch_chat(&self, id: i64, ts: DateTime<Utc>) -> Result<()> {
        let conn = self.get_conn().await?;
        conn.execute(
            "UPDATE chats SET last_message_ts = ?2
             WHERE id = ?1 AND (last_message_ts IS NULL OR last_message_ts < ?2)",
            (id, ts.to_rfc3339()),
        )
        .await?;
        Ok(())
    }

    pub async fn list_chats(
        &self,
        query: Option<&str>,
        limit: i64,
        archived_only: Option<bool>,
    ) -> Result<Vec<Chat>> {
        let conn = self.get_conn().await?;
        let mut chats = Vec::new();

        // Build archived filter clause
        let archived_clause = match archived_only {
            Some(true) => " AND archived = 1",
            Some(false) => " AND archived = 0",
            None => "",
        };

        if let Some(q) = query {
            let pattern = format!("%{}%", q);
            let sql = format!(
                "SELECT id, kind, name, username, last_message_ts, is_forum, last_sync_message_id, access_hash, archived FROM chats
                 WHERE (name LIKE ?1 OR username LIKE ?1){}
                 ORDER BY last_message_ts DESC LIMIT ?2",
                archived_clause
            );
            let mut rows = conn.query(&sql, (pattern.as_str(), limit)).await?;
            while let Some(row) = rows.next().await? {
                chats.push(row_to_chat(&row)?);
            }
        } else {
            let sql = format!(
                "SELECT id, kind, name, username, last_message_ts, is_forum, last_sync_message_id, access_hash, archived FROM chats
                 WHERE 1=1{}
                 ORDER BY last_message_ts DESC LIMIT ?1",
                archived_clause
            );
            let mut rows = conn.query(&sql, [limit]).await?;
            while let Some(row) = rows.next().await? {
                chats.push(row_to_chat(&row)?);
            }
        }
        Ok(chats)
    }

    pub async fn get_chat(&self, id: i64) -> Result<Option<Chat>> {
        let conn = self.get_conn().await?;
        let mut rows = conn
            .query(
                "SELECT id, kind, name, username, last_message_ts, is_forum, last_sync_message_id, access_hash, archived FROM chats WHERE id = ?1",
                [id],
            )
            .await?;
        if let Some(row) = rows.next().await? {
            Ok(Some(row_to_chat(&row)?))
        } else {
            Ok(None)
        }
    }

    /// Delete a chat from local database. Returns true if a chat was deleted.
    pub async fn delete_chat(&self, id: i64) -> Result<bool> {
        let conn = self.get_conn().await?;
        let affected = conn
            .execute("DELETE FROM chats WHERE id = ?1", [id])
            .await?;
        Ok(affected > 0)
    }

    /// Get the last sync message ID for a chat.
    pub async fn get_last_sync_message_id(&self, chat_id: i64) -> Result<Option<i64>> {
        let conn = self.get_conn().await?;
        let mut rows = conn
            .query(
                "SELECT last_sync_message_id FROM chats WHERE id = ?1",
                [chat_id],
            )
            .await?;
        if let Some(row) = rows.next().await? {
            Ok(row.get::<Option<i64>>(0)?)
        } else {
            Ok(None)
        }
    }

    /// List all chats that have a last_sync_message_id checkpoint set.
    pub async fn list_chats_with_checkpoint(&self) -> Result<Vec<Chat>> {
        let conn = self.get_conn().await?;
        let mut rows = conn
            .query(
                "SELECT id, kind, name, username, last_message_ts, is_forum, last_sync_message_id, access_hash, archived 
                 FROM chats WHERE last_sync_message_id IS NOT NULL 
                 ORDER BY last_message_ts DESC",
                (),
            )
            .await?;
        let mut chats = Vec::new();
        while let Some(row) = rows.next().await? {
            chats.push(row_to_chat(&row)?);
        }
        Ok(chats)
    }

    /// Update the last sync message ID for a chat.
    pub async fn update_last_sync_message_id(&self, chat_id: i64, new_id: i64) -> Result<()> {
        let conn = self.get_conn().await?;
        conn.execute(
            "UPDATE chats SET last_sync_message_id = ?2 
             WHERE id = ?1 AND (last_sync_message_id IS NULL OR last_sync_message_id < ?2)",
            (chat_id, new_id),
        )
        .await?;
        Ok(())
    }

    /// Get the highest message ID we have stored for a chat.
    #[allow(dead_code)]
    pub async fn get_highest_message_id(&self, chat_id: i64) -> Result<Option<i64>> {
        let conn = self.get_conn().await?;
        let mut rows = conn
            .query("SELECT MAX(id) FROM messages WHERE chat_id = ?1", [chat_id])
            .await?;
        if let Some(row) = rows.next().await? {
            Ok(row.get::<Option<i64>>(0)?)
        } else {
            Ok(None)
        }
    }

    /// Delete all messages for a chat from local database. Returns count of deleted messages.
    pub async fn delete_messages_by_chat(&self, chat_id: i64) -> Result<u64> {
        let conn = self.get_conn().await?;
        let affected = conn
            .execute("DELETE FROM messages WHERE chat_id = ?1", [chat_id])
            .await?;
        Ok(affected)
    }

    // --- Topics ---

    pub async fn upsert_topic(
        &self,
        chat_id: i64,
        topic_id: i32,
        name: &str,
        icon_color: i32,
        icon_emoji: Option<&str>,
        unread_count: i32,
    ) -> Result<()> {
        let conn = self.get_conn().await?;
        conn.execute(
            "INSERT INTO topics (chat_id, topic_id, name, icon_color, icon_emoji, unread_count)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(chat_id, topic_id) DO UPDATE SET
                name = CASE WHEN excluded.name != '' THEN excluded.name ELSE name END,
                icon_color = excluded.icon_color,
                icon_emoji = COALESCE(excluded.icon_emoji, icon_emoji),
                unread_count = excluded.unread_count",
            (
                chat_id,
                topic_id,
                name,
                icon_color,
                icon_emoji,
                unread_count,
            ),
        )
        .await?;
        Ok(())
    }

    pub async fn save_topics(&self, topics: &[Topic]) -> Result<()> {
        for t in topics {
            self.upsert_topic(
                t.chat_id,
                t.topic_id,
                &t.name,
                t.icon_color,
                t.icon_emoji.as_deref(),
                t.unread_count,
            )
            .await?;
        }
        Ok(())
    }

    pub async fn list_topics(&self, chat_id: i64) -> Result<Vec<Topic>> {
        let conn = self.get_conn().await?;
        let mut rows = conn
            .query(
                "SELECT chat_id, topic_id, name, icon_color, icon_emoji, unread_count FROM topics
                 WHERE chat_id = ?1 ORDER BY topic_id",
                [chat_id],
            )
            .await?;
        let mut topics = Vec::new();
        while let Some(row) = rows.next().await? {
            topics.push(row_to_topic(&row)?);
        }
        Ok(topics)
    }

    pub async fn get_topic(&self, chat_id: i64, topic_id: i32) -> Result<Option<Topic>> {
        let conn = self.get_conn().await?;
        let mut rows = conn
            .query(
                "SELECT chat_id, topic_id, name, icon_color, icon_emoji, unread_count FROM topics
                 WHERE chat_id = ?1 AND topic_id = ?2",
                (chat_id, topic_id),
            )
            .await?;
        if let Some(row) = rows.next().await? {
            Ok(Some(row_to_topic(&row)?))
        } else {
            Ok(None)
        }
    }

    // --- Contacts ---

    pub async fn upsert_contact(
        &self,
        user_id: i64,
        username: Option<&str>,
        first_name: &str,
        last_name: &str,
        phone: &str,
    ) -> Result<()> {
        let conn = self.get_conn().await?;
        conn.execute(
            "INSERT INTO contacts (user_id, username, first_name, last_name, phone)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(user_id) DO UPDATE SET
                username = COALESCE(excluded.username, username),
                first_name = CASE WHEN excluded.first_name != '' THEN excluded.first_name ELSE first_name END,
                last_name = CASE WHEN excluded.last_name != '' THEN excluded.last_name ELSE last_name END,
                phone = CASE WHEN excluded.phone != '' THEN excluded.phone ELSE phone END",
            (user_id, username, first_name, last_name, phone),
        )
        .await?;
        Ok(())
    }

    /// Find chats and contacts whose username (with or without `@`) or full
    /// name equals `query`, ignoring case. Used to turn names into peer IDs.
    pub async fn find_peers(&self, query: &str) -> Result<Vec<PeerMatch>> {
        let q = query.trim();
        let by_username = q.starts_with('@');
        let needle = q.trim_start_matches('@').to_lowercase();
        let conn = self.get_conn().await?;
        let mut matches: Vec<PeerMatch> = Vec::new();

        let chat_sql = if by_username {
            "SELECT id, kind, name, username FROM chats WHERE lower(username) = ?1"
        } else {
            "SELECT id, kind, name, username FROM chats
             WHERE lower(username) = ?1 OR lower(name) = ?1"
        };
        let mut rows = conn.query(chat_sql, [needle.as_str()]).await?;
        while let Some(row) = rows.next().await? {
            matches.push(PeerMatch {
                id: row.get::<i64>(0)?,
                kind: row.get::<String>(1)?,
                name: row.get::<String>(2)?,
                username: row.get::<Option<String>>(3)?,
            });
        }

        let contact_sql = if by_username {
            "SELECT user_id, first_name, last_name, username FROM contacts
             WHERE lower(username) = ?1"
        } else {
            "SELECT user_id, first_name, last_name, username FROM contacts
             WHERE lower(username) = ?1
                OR lower(trim(first_name || ' ' || last_name)) = ?1"
        };
        let mut rows = conn.query(contact_sql, [needle.as_str()]).await?;
        while let Some(row) = rows.next().await? {
            let id = row.get::<i64>(0)?;
            if matches.iter().any(|m| m.id == id) {
                continue;
            }
            let first = row.get::<String>(1)?;
            let last = row.get::<String>(2)?;
            matches.push(PeerMatch {
                id,
                kind: "user".to_string(),
                name: format!("{first} {last}").trim().to_string(),
                username: row.get::<Option<String>>(3)?,
            });
        }
        Ok(matches)
    }

    pub async fn search_contacts(&self, query: &str, limit: i64) -> Result<Vec<Contact>> {
        let pattern = format!("%{}%", query);
        let conn = self.get_conn().await?;
        let mut rows = conn
            .query(
                "SELECT user_id, username, first_name, last_name, phone FROM contacts
                 WHERE first_name LIKE ?1 OR last_name LIKE ?1 OR username LIKE ?1 OR phone LIKE ?1
                 ORDER BY first_name LIMIT ?2",
                (pattern.as_str(), limit),
            )
            .await?;
        let mut contacts = Vec::new();
        while let Some(row) = rows.next().await? {
            contacts.push(row_to_contact(&row)?);
        }
        Ok(contacts)
    }

    pub async fn get_contact(&self, user_id: i64) -> Result<Option<Contact>> {
        let conn = self.get_conn().await?;
        let mut rows = conn
            .query(
                "SELECT user_id, username, first_name, last_name, phone FROM contacts WHERE user_id = ?1",
                [user_id],
            )
            .await?;
        if let Some(row) = rows.next().await? {
            Ok(Some(row_to_contact(&row)?))
        } else {
            Ok(None)
        }
    }

    pub async fn list_contacts(&self, limit: Option<i64>) -> Result<Vec<Contact>> {
        let query = match limit {
            Some(l) => format!(
                "SELECT user_id, username, first_name, last_name, phone FROM contacts ORDER BY first_name LIMIT {}",
                l
            ),
            None => "SELECT user_id, username, first_name, last_name, phone FROM contacts ORDER BY first_name".to_string(),
        };
        let conn = self.get_conn().await?;
        let mut rows = conn.query(&query, ()).await?;
        let mut contacts = Vec::new();
        while let Some(row) = rows.next().await? {
            contacts.push(row_to_contact(&row)?);
        }
        Ok(contacts)
    }

    // --- Messages ---

    pub async fn upsert_message(&self, p: UpsertMessageParams) -> Result<()> {
        let ts_str = p.ts.to_rfc3339();
        let edit_ts_str = p.edit_ts.map(|t| t.to_rfc3339());
        let from_me_int = p.from_me as i64;

        let conn = self.get_conn().await?;
        conn.execute(
            UPSERT_MESSAGE_SQL,
            (
                p.id,
                p.chat_id,
                p.sender_id,
                ts_str.as_str(),
                edit_ts_str.as_deref(),
                from_me_int,
                p.text.as_str(),
                p.media_type.as_deref(),
                p.media_path.as_deref(),
                p.reply_to_id,
                p.topic_id,
                0_i64,
            ),
        )
        .await?;
        Ok(())
    }

    /// Store messages from a live read in one transaction.
    pub async fn cache_messages(&self, messages: &[Message]) -> Result<()> {
        if messages.is_empty() {
            return Ok(());
        }
        let mut conn = self.get_conn().await?;
        let transaction = conn.transaction().await?;
        for m in messages {
            transaction
                .execute(
                    UPSERT_MESSAGE_SQL,
                    (
                        m.id,
                        m.chat_id,
                        m.sender_id,
                        m.ts.to_rfc3339(),
                        m.edit_ts.map(|t| t.to_rfc3339()),
                        m.from_me as i64,
                        m.text.as_str(),
                        m.media_type.as_deref(),
                        m.media_path.as_deref(),
                        m.reply_to_id,
                        m.topic_id,
                        1_i64,
                    ),
                )
                .await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    /// Tie the database to a Telegram account. False when it already holds
    /// another account's data. An untagged or empty database is claimed.
    pub async fn claim_account(&self, user_id: i64) -> Result<bool> {
        let conn = self.get_conn().await?;
        let owner: Option<i64> = {
            let mut rows = conn.query("SELECT user_id FROM cache_account", ()).await?;
            match rows.next().await? {
                Some(row) => Some(row.get(0)?),
                None => None,
            }
        };
        if owner == Some(user_id) {
            return Ok(true);
        }
        let rows = self.count_messages().await?
            + self.count_chats().await?
            + self.count_contacts().await?;
        if owner.is_some() && rows > 0 {
            return Ok(false);
        }
        conn.execute("DELETE FROM cache_account", ()).await?;
        conn.execute("INSERT INTO cache_account (user_id) VALUES (?1)", [user_id])
            .await?;
        Ok(true)
    }

    pub async fn list_messages(&self, p: ListMessagesParams) -> Result<Vec<Message>> {
        let conn = self.get_conn().await?;

        // Build dynamic SQL using positional parameters
        let mut conditions = vec!["1=1".to_string()];
        let mut param_idx = 1;

        let chat_filter = p.chat_id.map(|_| {
            let cond = format!("m.chat_id = ?{}", param_idx);
            param_idx += 1;
            cond
        });
        if let Some(c) = &chat_filter {
            conditions.push(c.clone());
        }

        let topic_filter = p.topic_id.map(|_| {
            let cond = format!("m.topic_id = ?{}", param_idx);
            param_idx += 1;
            cond
        });
        if let Some(c) = &topic_filter {
            conditions.push(c.clone());
        }

        let after_filter = p.after.as_ref().map(|_| {
            let cond = format!("m.ts > ?{}", param_idx);
            param_idx += 1;
            cond
        });
        if let Some(c) = &after_filter {
            conditions.push(c.clone());
        }

        let before_filter = p.before.as_ref().map(|_| {
            let cond = format!("m.ts < ?{}", param_idx);
            param_idx += 1;
            cond
        });
        if let Some(c) = &before_filter {
            conditions.push(c.clone());
        }

        // For ignore_chats, we'll use NOT IN with literal values (safe since they're i64)
        if !p.ignore_chats.is_empty() {
            let ids: Vec<String> = p.ignore_chats.iter().map(|id| id.to_string()).collect();
            conditions.push(format!("m.chat_id NOT IN ({})", ids.join(",")));
        }

        if p.ignore_channels {
            conditions.push("COALESCE(c.kind, '') != 'channel'".to_string());
        }

        // Limit param
        let limit_param_idx = param_idx;

        let sql = format!(
            "SELECT m.id, m.chat_id, m.sender_id, m.ts, m.edit_ts, m.from_me, m.text, m.media_type, m.media_path, m.reply_to_id, m.topic_id
             FROM messages m
             LEFT JOIN chats c ON c.id = m.chat_id
             WHERE {} ORDER BY m.ts DESC LIMIT ?{}",
            conditions.join(" AND "),
            limit_param_idx
        );

        // Build params tuple dynamically
        use turso::Value;
        let mut params: Vec<Value> = Vec::new();

        if let Some(chat_id) = p.chat_id {
            params.push(Value::Integer(chat_id));
        }
        if let Some(topic_id) = p.topic_id {
            params.push(Value::Integer(topic_id as i64));
        }
        if let Some(ref after) = p.after {
            params.push(Value::Text(after.to_rfc3339()));
        }
        if let Some(ref before) = p.before {
            params.push(Value::Text(before.to_rfc3339()));
        }
        params.push(Value::Integer(p.limit));

        let mut rows = conn.query(&sql, turso::params_from_iter(params)).await?;

        let mut msgs = Vec::new();
        while let Some(row) = rows.next().await? {
            msgs.push(row_to_message(&row)?);
        }
        msgs.reverse(); // chronological order
        Ok(msgs)
    }

    pub async fn search_messages(&self, p: SearchMessagesParams) -> Result<Vec<Message>> {
        let query = p
            .query
            .as_deref()
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(str::to_string);
        match query {
            None => self.search_messages_filtered(&p).await,
            Some(q) if self.has_fts => self.search_messages_fts(&q, &p).await,
            Some(q) => self.search_messages_like(&q, &p).await,
        }
    }

    fn append_search_filters(
        p: &SearchMessagesParams,
        conditions: &mut Vec<String>,
        params: &mut Vec<turso::Value>,
        param_idx: &mut usize,
    ) {
        use turso::Value;

        if let Some(chat_id) = p.chat_id {
            conditions.push(format!("m.chat_id = ?{}", *param_idx));
            params.push(Value::Integer(chat_id));
            *param_idx += 1;
        }
        if let Some(topic_id) = p.topic_id {
            conditions.push(format!("m.topic_id = ?{}", *param_idx));
            params.push(Value::Integer(topic_id as i64));
            *param_idx += 1;
        }
        match p.from {
            Some(SenderFilter::Me) => {
                conditions.push("m.from_me = 1".to_string());
            }
            Some(SenderFilter::UserId(from_id)) => {
                conditions.push(format!("m.sender_id = ?{}", *param_idx));
                params.push(Value::Integer(from_id));
                *param_idx += 1;
            }
            None => {}
        }
        if p.media_type.as_deref() == Some(ANY_MEDIA) {
            conditions.push("m.media_type IS NOT NULL".to_string());
        } else if let Some(ref media_type) = p.media_type {
            conditions.push(format!("m.media_type = ?{}", *param_idx));
            params.push(Value::Text(media_type.clone()));
            *param_idx += 1;
        }
        if let Some(ref after) = p.after {
            conditions.push(format!("m.ts >= ?{}", *param_idx));
            params.push(Value::Text(after.to_rfc3339()));
            *param_idx += 1;
        }
        if let Some(ref before) = p.before {
            conditions.push(format!("m.ts < ?{}", *param_idx));
            params.push(Value::Text(before.to_rfc3339()));
            *param_idx += 1;
        }
        if !p.ignore_chats.is_empty() {
            let ids: Vec<String> = p.ignore_chats.iter().map(|id| id.to_string()).collect();
            conditions.push(format!("m.chat_id NOT IN ({})", ids.join(",")));
        }
        if p.ignore_channels {
            conditions.push("COALESCE(c.kind, '') != 'channel'".to_string());
        }
    }

    async fn search_messages_filtered(&self, p: &SearchMessagesParams) -> Result<Vec<Message>> {
        use turso::Value;

        let mut conditions = vec!["1=1".to_string()];
        let mut params: Vec<Value> = Vec::new();
        let mut param_idx = 1;
        Self::append_search_filters(p, &mut conditions, &mut params, &mut param_idx);

        let sql = format!(
            "SELECT m.id, m.chat_id, m.sender_id, m.ts, m.edit_ts, m.from_me, m.text, m.media_type, m.media_path, m.reply_to_id, m.topic_id
             FROM messages m
             LEFT JOIN chats c ON c.id = m.chat_id
             WHERE {} ORDER BY m.ts DESC LIMIT ?{}",
            conditions.join(" AND "),
            param_idx
        );
        params.push(Value::Integer(p.limit));

        let conn = self.get_conn().await?;
        let mut rows = conn.query(&sql, turso::params_from_iter(params)).await?;

        let mut msgs = Vec::new();
        while let Some(row) = rows.next().await? {
            msgs.push(row_to_message(&row)?);
        }
        Ok(msgs)
    }

    async fn search_messages_fts(
        &self,
        query: &str,
        p: &SearchMessagesParams,
    ) -> Result<Vec<Message>> {
        use turso::Value;

        let mut conditions = vec!["messages_fts MATCH ?1".to_string()];
        let mut params: Vec<Value> = vec![Value::Text(query.to_string())];
        let mut param_idx = 2;
        Self::append_search_filters(p, &mut conditions, &mut params, &mut param_idx);

        let sql = format!(
            "SELECT m.id, m.chat_id, m.sender_id, m.ts, m.edit_ts, m.from_me, m.text, m.media_type, m.media_path, m.reply_to_id, m.topic_id,
                    snippet(messages_fts, 0, '»', '«', '…', 40) as snippet
             FROM messages m
             JOIN messages_fts ON messages_fts.rowid = m.rowid
             LEFT JOIN chats c ON c.id = m.chat_id
             WHERE {} ORDER BY m.ts DESC LIMIT ?{}",
            conditions.join(" AND "),
            param_idx
        );
        params.push(Value::Integer(p.limit));

        let conn = self.get_conn().await?;
        let mut rows = conn.query(&sql, turso::params_from_iter(params)).await?;

        let mut msgs = Vec::new();
        while let Some(row) = rows.next().await? {
            let mut m = row_to_message(&row)?;
            m.snippet = row.get::<String>(11).unwrap_or_default();
            msgs.push(m);
        }
        Ok(msgs)
    }

    async fn search_messages_like(
        &self,
        query: &str,
        p: &SearchMessagesParams,
    ) -> Result<Vec<Message>> {
        use turso::Value;

        let pattern = format!("%{}%", query);
        let mut conditions = vec!["m.text LIKE ?1".to_string()];
        let mut params: Vec<Value> = vec![Value::Text(pattern)];
        let mut param_idx = 2;
        Self::append_search_filters(p, &mut conditions, &mut params, &mut param_idx);

        let sql = format!(
            "SELECT m.id, m.chat_id, m.sender_id, m.ts, m.edit_ts, m.from_me, m.text, m.media_type, m.media_path, m.reply_to_id, m.topic_id
             FROM messages m
             LEFT JOIN chats c ON c.id = m.chat_id
             WHERE {} ORDER BY m.ts DESC LIMIT ?{}",
            conditions.join(" AND "),
            param_idx
        );
        params.push(Value::Integer(p.limit));

        let conn = self.get_conn().await?;
        let mut rows = conn.query(&sql, turso::params_from_iter(params)).await?;

        let mut msgs = Vec::new();
        while let Some(row) = rows.next().await? {
            msgs.push(row_to_message(&row)?);
        }
        Ok(msgs)
    }

    pub async fn message_context(
        &self,
        chat_id: i64,
        msg_id: i64,
        before: i64,
        after: i64,
    ) -> Result<Vec<Message>> {
        // Get the target message timestamp
        let ts: String = {
            let conn = self.get_conn().await?;
            let mut rows = conn
                .query(
                    "SELECT ts FROM messages WHERE chat_id = ?1 AND id = ?2",
                    (chat_id, msg_id),
                )
                .await?;
            match rows.next().await? {
                Some(row) => row.get(0)?,
                None => anyhow::bail!("Message {}/{} not found", chat_id, msg_id),
            }
        };

        // Messages before
        let before_msgs = {
            let conn = self.get_conn().await?;
            let mut before_rows = conn
                .query(
                    "SELECT id, chat_id, sender_id, ts, edit_ts, from_me, text, media_type, media_path, reply_to_id, topic_id
                     FROM messages WHERE chat_id = ?1 AND ts < ?2 ORDER BY ts DESC LIMIT ?3",
                    (chat_id, ts.as_str(), before),
                )
                .await?;
            let mut before_msgs = Vec::new();
            while let Some(row) = before_rows.next().await? {
                before_msgs.push(row_to_message(&row)?);
            }
            before_msgs.reverse();
            before_msgs
        };

        // The target message
        let target = {
            let conn = self.get_conn().await?;
            let mut target_rows = conn
                .query(
                    "SELECT id, chat_id, sender_id, ts, edit_ts, from_me, text, media_type, media_path, reply_to_id, topic_id
                     FROM messages WHERE chat_id = ?1 AND id = ?2",
                    (chat_id, msg_id),
                )
                .await?;
            match target_rows.next().await? {
                Some(row) => row_to_message(&row)?,
                None => anyhow::bail!("Message not found"),
            }
        };

        // Messages after
        let after_msgs = {
            let conn = self.get_conn().await?;
            let mut after_rows = conn
                .query(
                    "SELECT id, chat_id, sender_id, ts, edit_ts, from_me, text, media_type, media_path, reply_to_id, topic_id
                     FROM messages WHERE chat_id = ?1 AND ts > ?2 ORDER BY ts ASC LIMIT ?3",
                    (chat_id, ts.as_str(), after),
                )
                .await?;
            let mut after_msgs = Vec::new();
            while let Some(row) = after_rows.next().await? {
                after_msgs.push(row_to_message(&row)?);
            }
            after_msgs
        };

        let mut result = before_msgs;
        result.push(target);
        result.extend(after_msgs);
        Ok(result)
    }

    /// Update a message's text (for edits)
    pub async fn update_message_text(
        &self,
        chat_id: i64,
        msg_id: i64,
        new_text: &str,
    ) -> Result<()> {
        let edit_ts = Utc::now().to_rfc3339();
        let conn = self.get_conn().await?;
        conn.execute(
            "UPDATE messages SET text = ?1, edit_ts = ?2 WHERE chat_id = ?3 AND id = ?4",
            (new_text, edit_ts.as_str(), chat_id, msg_id),
        )
        .await?;
        Ok(())
    }

    pub async fn get_message(&self, chat_id: i64, msg_id: i64) -> Result<Option<Message>> {
        let conn = self.get_conn().await?;
        let mut rows = conn
            .query(
                "SELECT id, chat_id, sender_id, ts, edit_ts, from_me, text, media_type, media_path, reply_to_id, topic_id
                 FROM messages WHERE chat_id = ?1 AND id = ?2",
                (chat_id, msg_id),
            )
            .await?;
        if let Some(row) = rows.next().await? {
            Ok(Some(row_to_message(&row)?))
        } else {
            Ok(None)
        }
    }

    // --- Count methods (for clear command) ---

    pub async fn count_messages(&self) -> Result<u64> {
        let conn = self.get_conn().await?;
        let mut rows = conn.query("SELECT COUNT(*) FROM messages", ()).await?;
        if let Some(row) = rows.next().await? {
            Ok(row.get::<i64>(0)? as u64)
        } else {
            Ok(0)
        }
    }

    pub async fn count_chats(&self) -> Result<u64> {
        let conn = self.get_conn().await?;
        let mut rows = conn.query("SELECT COUNT(*) FROM chats", ()).await?;
        if let Some(row) = rows.next().await? {
            Ok(row.get::<i64>(0)? as u64)
        } else {
            Ok(0)
        }
    }

    pub async fn count_topics(&self) -> Result<u64> {
        let conn = self.get_conn().await?;
        let mut rows = conn.query("SELECT COUNT(*) FROM topics", ()).await?;
        if let Some(row) = rows.next().await? {
            Ok(row.get::<i64>(0)? as u64)
        } else {
            Ok(0)
        }
    }

    pub async fn count_contacts(&self) -> Result<u64> {
        let conn = self.get_conn().await?;
        let mut rows = conn.query("SELECT COUNT(*) FROM contacts", ()).await?;
        if let Some(row) = rows.next().await? {
            Ok(row.get::<i64>(0)? as u64)
        } else {
            Ok(0)
        }
    }

    // --- Clear methods (for clear command) ---

    pub async fn clear_messages(&self) -> Result<u64> {
        let conn = self.get_conn().await?;
        let _ = conn.execute("DELETE FROM messages_fts", ()).await;
        let affected = conn.execute("DELETE FROM messages", ()).await?;
        Ok(affected)
    }

    pub async fn clear_chats(&self) -> Result<u64> {
        let conn = self.get_conn().await?;
        let affected = conn.execute("DELETE FROM chats", ()).await?;
        Ok(affected)
    }

    pub async fn clear_topics(&self) -> Result<u64> {
        let conn = self.get_conn().await?;
        let affected = conn.execute("DELETE FROM topics", ()).await?;
        Ok(affected)
    }

    pub async fn clear_contacts(&self) -> Result<u64> {
        let conn = self.get_conn().await?;
        let affected = conn.execute("DELETE FROM contacts", ()).await?;
        Ok(affected)
    }

    /// Get the oldest synced message ID for a chat (lowest message ID).
    /// Rows cached from live reads do not count: history around them is missing.
    pub async fn get_oldest_message_id(
        &self,
        chat_id: i64,
        topic_id: Option<i32>,
    ) -> Result<Option<i64>> {
        let conn = self.get_conn().await?;
        let mut rows = if let Some(tid) = topic_id {
            conn.query(
                "SELECT MIN(id) FROM messages WHERE chat_id = ?1 AND topic_id = ?2 AND from_cache = 0",
                (chat_id, tid),
            )
            .await?
        } else {
            conn.query(
                "SELECT MIN(id) FROM messages WHERE chat_id = ?1 AND from_cache = 0",
                [chat_id],
            )
            .await?
        };
        if let Some(row) = rows.next().await? {
            Ok(row.get::<Option<i64>>(0)?)
        } else {
            Ok(None)
        }
    }

    /// Prune old messages for a chat, keeping only the N most recent messages.
    pub async fn prune_messages(&self, chat_id: i64, keep_count: usize) -> Result<u64> {
        // Find the message ID threshold
        let threshold_id: Option<i64> = {
            let conn = self.get_conn().await?;
            let mut rows = conn
                .query(
                    "SELECT id FROM messages WHERE chat_id = ?1 ORDER BY id DESC LIMIT 1 OFFSET ?2",
                    (chat_id, keep_count as i64),
                )
                .await?;
            if let Some(row) = rows.next().await? {
                Some(row.get(0)?)
            } else {
                None
            }
        };

        if let Some(threshold) = threshold_id {
            // Delete messages older than the threshold
            let conn = self.get_conn().await?;
            let deleted = conn
                .execute(
                    "DELETE FROM messages WHERE chat_id = ?1 AND id <= ?2",
                    (chat_id, threshold),
                )
                .await?;
            Ok(deleted)
        } else {
            Ok(0)
        }
    }

    /// Prune messages across all chats, keeping only N most recent per chat.
    pub async fn prune_all_chats(&self, keep_count: usize) -> Result<u64> {
        // Get all chat IDs that have messages
        let chat_ids: Vec<i64> = {
            let conn = self.get_conn().await?;
            let mut rows = conn
                .query("SELECT DISTINCT chat_id FROM messages", ())
                .await?;
            let mut ids = Vec::new();
            while let Some(row) = rows.next().await? {
                ids.push(row.get::<i64>(0)?);
            }
            ids
        };

        let mut total_deleted = 0u64;
        for chat_id in chat_ids {
            total_deleted += self.prune_messages(chat_id, keep_count).await?;
        }
        Ok(total_deleted)
    }
}

fn parse_ts(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

fn row_to_chat(row: &Row) -> Result<Chat> {
    Ok(Chat {
        id: row.get(0)?,
        kind: row.get(1)?,
        name: row.get(2)?,
        username: row.get::<Option<String>>(3)?,
        last_message_ts: row.get::<Option<String>>(4)?.map(|s| parse_ts(&s)),
        is_forum: row.get::<i64>(5).unwrap_or(0) != 0,
        last_sync_message_id: row.get::<Option<i64>>(6).ok().flatten(),
        access_hash: row.get::<Option<i64>>(7).ok().flatten(),
        archived: row.get::<i64>(8).unwrap_or(0) != 0,
    })
}

fn row_to_contact(row: &Row) -> Result<Contact> {
    let user_id: i64 = row.get(0)?;
    let username: Option<String> = row.get::<Option<String>>(1)?;
    let first_name: String = row.get(2)?;
    let last_name: String = row.get(3)?;
    let phone: String = row.get(4)?;
    let name = crate::human_peer::user_full_name(&first_name, &last_name);
    Ok(Contact {
        id: user_id,
        user_id,
        name,
        username,
        first_name,
        last_name,
        phone,
    })
}

fn row_to_topic(row: &Row) -> Result<Topic> {
    Ok(Topic {
        chat_id: row.get(0)?,
        topic_id: row.get(1)?,
        name: row.get(2)?,
        icon_color: row.get(3)?,
        icon_emoji: row.get::<Option<String>>(4)?,
        unread_count: row.get::<Option<i32>>(5)?.unwrap_or(0),
    })
}

fn row_to_message(row: &Row) -> Result<Message> {
    Ok(Message {
        id: row.get(0)?,
        chat_id: row.get(1)?,
        sender_id: row.get(2)?,
        ts: row.get::<String>(3).map(|s| parse_ts(&s))?,
        edit_ts: row.get::<Option<String>>(4)?.map(|s| parse_ts(&s)),
        from_me: row.get::<i64>(5)? != 0,
        text: row.get(6)?,
        media_type: row.get::<Option<String>>(7)?,
        media_path: row.get::<Option<String>>(8)?,
        reply_to_id: row.get::<Option<i64>>(9)?,
        topic_id: row.get::<Option<i32>>(10).ok().flatten(),
        snippet: String::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn upsert_then_search_and_list() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(&dir.path().to_string_lossy()).await?;
        store
            .upsert_chat(42, "group", "Team", None, None, false, None, false)
            .await?;
        store
            .upsert_message(UpsertMessageParams {
                id: 1,
                chat_id: 42,
                sender_id: 7,
                ts: Utc::now(),
                edit_ts: None,
                from_me: false,
                text: "the project deadline is friday".into(),
                media_type: None,
                media_path: None,
                reply_to_id: None,
                topic_id: None,
            })
            .await?;

        let found = store
            .search_messages(SearchMessagesParams {
                query: Some("deadline".into()),
                chat_id: None,
                topic_id: None,
                from: None,
                limit: 10,
                media_type: None,
                after: None,
                before: None,
                ignore_chats: vec![],
                ignore_channels: false,
            })
            .await?;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, 1);

        let listed = store
            .list_messages(ListMessagesParams {
                chat_id: Some(42),
                topic_id: None,
                limit: 10,
                after: None,
                before: None,
                ignore_chats: vec![],
                ignore_channels: false,
            })
            .await?;
        assert_eq!(listed.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn search_from_me_without_query_and_with_dates() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(&dir.path().to_string_lossy()).await?;
        store
            .upsert_chat(10, "user", "Alice", None, None, false, None, false)
            .await?;
        store
            .upsert_chat(20, "group", "Team", None, None, false, None, false)
            .await?;

        let t1 = DateTime::parse_from_rfc3339("2026-01-10T10:00:00Z")?.with_timezone(&Utc);
        let t2 = DateTime::parse_from_rfc3339("2026-01-15T10:00:00Z")?.with_timezone(&Utc);
        let t3 = DateTime::parse_from_rfc3339("2026-01-20T10:00:00Z")?.with_timezone(&Utc);

        // Outgoing via `send` (sender_id = 0, from_me = true)
        store
            .upsert_message(UpsertMessageParams {
                id: 1,
                chat_id: 10,
                sender_id: 0,
                ts: t1,
                edit_ts: None,
                from_me: true,
                text: "hey alice".into(),
                media_type: None,
                media_path: None,
                reply_to_id: None,
                topic_id: None,
            })
            .await?;
        // Incoming from Alice
        store
            .upsert_message(UpsertMessageParams {
                id: 2,
                chat_id: 10,
                sender_id: 10,
                ts: t2,
                edit_ts: None,
                from_me: false,
                text: "hi back".into(),
                media_type: None,
                media_path: None,
                reply_to_id: None,
                topic_id: None,
            })
            .await?;
        // Outgoing synced in group chat (non-zero sender_id, from_me = true)
        store
            .upsert_message(UpsertMessageParams {
                id: 3,
                chat_id: 20,
                sender_id: 999,
                ts: t3,
                edit_ts: None,
                from_me: true,
                text: "shipping update".into(),
                media_type: None,
                media_path: None,
                reply_to_id: None,
                topic_id: None,
            })
            .await?;

        let mine = store
            .search_messages(SearchMessagesParams {
                query: None,
                chat_id: None,
                topic_id: None,
                from: Some(SenderFilter::Me),
                limit: 10,
                media_type: None,
                after: None,
                before: None,
                ignore_chats: vec![],
                ignore_channels: false,
            })
            .await?;
        let ids: Vec<(i64, i64)> = mine.iter().map(|m| (m.chat_id, m.id)).collect();
        assert_eq!(ids, vec![(20, 3), (10, 1)]);

        // With empty query string and date filter
        let after = DateTime::parse_from_rfc3339("2026-01-12T00:00:00Z")?.with_timezone(&Utc);
        let recent_mine = store
            .search_messages(SearchMessagesParams {
                query: Some("   ".into()),
                chat_id: None,
                topic_id: None,
                from: Some(SenderFilter::Me),
                limit: 10,
                media_type: None,
                after: Some(after),
                before: None,
                ignore_chats: vec![],
                ignore_channels: false,
            })
            .await?;
        assert_eq!(recent_mine.len(), 1);
        assert_eq!(recent_mine[0].id, 3);

        // Combining text query with from = Me
        let matched = store
            .search_messages(SearchMessagesParams {
                query: Some("alice".into()),
                chat_id: None,
                topic_id: None,
                from: Some(SenderFilter::Me),
                limit: 10,
                media_type: None,
                after: None,
                before: None,
                ignore_chats: vec![],
                ignore_channels: false,
            })
            .await?;
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].id, 1);

        Ok(())
    }

    fn cached(id: i64, text: &str, media_type: Option<&str>) -> Message {
        Message {
            id,
            chat_id: 42,
            sender_id: 7,
            ts: Utc::now(),
            edit_ts: None,
            from_me: false,
            text: text.into(),
            media_type: media_type.map(str::to_string),
            media_path: None,
            reply_to_id: None,
            topic_id: None,
            snippet: String::new(),
        }
    }

    #[tokio::test]
    async fn cached_rows_do_not_move_the_backfill_offset() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(&dir.path().to_string_lossy()).await?;
        store
            .cache_messages(&[cached(5, "old hit", Some("photo")), cached(90, "new", None)])
            .await?;
        assert_eq!(store.get_oldest_message_id(42, None).await?, None);

        // Syncing the same message makes it part of the contiguous history,
        // and caching it again does not undo that.
        store
            .upsert_message(UpsertMessageParams {
                id: 90,
                chat_id: 42,
                sender_id: 7,
                ts: Utc::now(),
                edit_ts: None,
                from_me: false,
                text: "new".into(),
                media_type: None,
                media_path: None,
                reply_to_id: None,
                topic_id: None,
            })
            .await?;
        store.cache_messages(&[cached(90, "new", None)]).await?;
        assert_eq!(store.get_oldest_message_id(42, None).await?, Some(90));

        let by_type = |media_type: &str| SearchMessagesParams {
            query: None,
            chat_id: Some(42),
            topic_id: None,
            from: None,
            limit: 10,
            media_type: Some(media_type.into()),
            after: None,
            before: None,
            ignore_chats: vec![],
            ignore_channels: false,
        };
        assert_eq!(store.search_messages(by_type("photo")).await?.len(), 1);
        assert_eq!(store.search_messages(by_type(ANY_MEDIA)).await?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn rows_from_an_older_database_count_as_synced() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("tgcli.db");
        {
            let db = Builder::new_local(&path.to_string_lossy()).build().await?;
            let conn = db.connect()?;
            conn.execute(
                "CREATE TABLE messages (
                    id INTEGER NOT NULL,
                    chat_id INTEGER NOT NULL,
                    sender_id INTEGER NOT NULL DEFAULT 0,
                    ts TEXT NOT NULL,
                    edit_ts TEXT,
                    from_me INTEGER NOT NULL DEFAULT 0,
                    text TEXT NOT NULL DEFAULT '',
                    media_type TEXT,
                    media_path TEXT,
                    reply_to_id INTEGER,
                    topic_id INTEGER,
                    PRIMARY KEY (chat_id, id)
                )",
                (),
            )
            .await?;
            conn.execute(
                "INSERT INTO messages (id, chat_id, ts, text)
                 VALUES (50, 42, '2026-01-10T10:00:00+00:00', 'synced')",
                (),
            )
            .await?;
        }
        let store = Store::open(&dir.path().to_string_lossy()).await?;
        store.cache_messages(&[cached(5, "old hit", None)]).await?;
        assert_eq!(store.get_oldest_message_id(42, None).await?, Some(50));
        Ok(())
    }

    #[tokio::test]
    async fn database_belongs_to_one_account() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(&dir.path().to_string_lossy()).await?;
        assert!(store.claim_account(1).await?);
        assert!(store.claim_account(2).await?, "an empty database can move");
        store.cache_messages(&[cached(5, "hi", None)]).await?;
        assert!(store.claim_account(2).await?);
        assert!(!store.claim_account(1).await?);
        Ok(())
    }

    #[tokio::test]
    async fn touch_chat_keeps_kind_and_archived() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(&dir.path().to_string_lossy()).await?;
        store
            .upsert_chat(42, "channel", "Team", None, None, false, Some(9), true)
            .await?;

        let now = Utc::now();
        store.touch_chat(42, now).await?;
        store.touch_chat(43, now).await?;

        let chat = store.get_chat(42).await?.expect("chat 42 was inserted");
        assert_eq!(chat.kind, "channel");
        assert!(chat.archived);
        assert_eq!(chat.access_hash, Some(9));
        assert_eq!(
            chat.last_message_ts.map(|t| t.timestamp()),
            Some(now.timestamp())
        );
        assert!(store.get_chat(43).await?.is_none());
        Ok(())
    }
}
