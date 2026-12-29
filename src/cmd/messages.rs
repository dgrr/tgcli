use crate::app::buttons::{ButtonInfo, ClickOutcome, ClickParams, ClickTarget};
use crate::app::App;
use crate::cloud::{self, Source};
use crate::out;
use crate::store::{self, Store};
use crate::Cli;
use anyhow::Result;
use chrono::{DateTime, Utc};
use clap::{Subcommand, ValueEnum};

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ExportFormat {
    Json,
    Csv,
}

#[derive(Subcommand, Debug, Clone)]
pub enum MessagesCommand {
    /// Fetch older messages from Telegram (backfill history)
    Fetch {
        /// Chat ID, @username or exact name
        #[arg(long)]
        chat: i64,
        /// Topic ID (for forum groups)
        #[arg(long)]
        topic: Option<i32>,
        /// Number of messages to fetch
        #[arg(long, default_value = "100")]
        limit: usize,
        /// Suppress progress output
        #[arg(long, default_value_t = false)]
        no_progress: bool,
    },
    /// List messages
    ///
    /// Covers bulk reads across chats, such as every message the user sent across all chats (use a higher limit).
    List {
        /// Chat ID, @username or exact name
        #[arg(long)]
        chat: Option<i64>,
        /// Topic ID (for forum groups)
        #[arg(long)]
        topic: Option<i32>,
        /// Limit results
        #[arg(long, default_value = "50")]
        limit: i64,
        /// Only messages after this time (RFC3339, YYYY-MM-DD, 'today', 'yesterday', or relative like '1 week ago')
        #[arg(long, visible_alias = "since")]
        after: Option<String>,
        /// Only messages before this time (RFC3339, YYYY-MM-DD, 'today', 'yesterday', or relative like '1 week ago')
        #[arg(long, visible_alias = "until")]
        before: Option<String>,
        /// Only messages from today
        #[arg(long)]
        today: bool,
        /// Only messages from yesterday
        #[arg(long)]
        yesterday: bool,
        /// Chat IDs to exclude (repeatable)
        #[arg(long = "ignore", value_name = "CHAT_ID")]
        ignore_chats: Vec<i64>,
        /// Exclude channels
        #[arg(long)]
        ignore_channels: bool,
        /// Stream messages as JSONL (one JSON object per line)
        #[arg(long)]
        stream: bool,
        /// Where to read (default: cloud)
        #[arg(long, value_enum)]
        source: Option<Source>,
    },
    /// Search messages
    ///
    /// Covers bulk reads across all chats, such as every message the user sent across all chats (use --from me, with or without a query).
    Search {
        /// Search query (optional when using filters such as --from, --chat, --media-type or dates)
        query: Option<String>,
        /// Chat ID filter; also takes @username or exact name
        #[arg(long)]
        chat: Option<i64>,
        /// Topic ID (for forum groups)
        #[arg(long)]
        topic: Option<i32>,
        /// Sender filter: "me", numeric ID, @username or exact name
        #[arg(long)]
        from: Option<store::SenderFilter>,
        /// Limit results
        #[arg(long, default_value = "50")]
        limit: i64,
        /// Media type filter
        #[arg(long, name = "type")]
        media_type: Option<String>,
        /// Only messages after this time (RFC3339, YYYY-MM-DD, 'today', or 'yesterday')
        #[arg(long)]
        after: Option<String>,
        /// Only messages before this time (RFC3339, YYYY-MM-DD, 'today', or 'yesterday')
        #[arg(long)]
        before: Option<String>,
        /// Only messages from today
        #[arg(long)]
        today: bool,
        /// Only messages from yesterday
        #[arg(long)]
        yesterday: bool,
        /// Chat IDs to exclude (repeatable)
        #[arg(long = "ignore", value_name = "CHAT_ID")]
        ignore_chats: Vec<i64>,
        /// Exclude channels
        #[arg(long)]
        ignore_channels: bool,
        /// Search on Telegram, same as --source cloud
        #[arg(long)]
        global: bool,
        /// Where to read (default: cloud)
        #[arg(long, value_enum)]
        source: Option<Source>,
    },
    /// Export messages to stdout (JSON or CSV)
    Export {
        /// Chat ID, @username or exact name
        #[arg(long)]
        chat: i64,
        /// Output format
        #[arg(long, value_enum, default_value = "json")]
        format: ExportFormat,
        /// Maximum messages to export (default: all)
        #[arg(long)]
        limit: Option<i64>,
        /// Only messages after this time
        #[arg(long)]
        after: Option<String>,
        /// Only messages before this time
        #[arg(long)]
        before: Option<String>,
        /// Only messages from today
        #[arg(long)]
        today: bool,
        /// Only messages from yesterday
        #[arg(long)]
        yesterday: bool,
    },
    /// Show message context around a message
    Context {
        /// Chat ID, @username or exact name
        #[arg(long)]
        chat: i64,
        /// Message ID
        #[arg(long)]
        id: i64,
        /// Messages before
        #[arg(long, default_value = "5")]
        before: i64,
        /// Messages after
        #[arg(long, default_value = "5")]
        after: i64,
        /// Where to read (default: cloud)
        #[arg(long, value_enum)]
        source: Option<Source>,
    },
    /// Show a single message
    Show {
        /// Chat ID, @username or exact name
        #[arg(long)]
        chat: i64,
        /// Message ID
        #[arg(long)]
        id: i64,
        /// Where to read (default: cloud)
        #[arg(long, value_enum)]
        source: Option<Source>,
    },
    /// Delete messages from a chat (always deletes for everyone)
    Delete {
        /// Chat ID, @username or exact name
        #[arg(long)]
        chat: i64,
        /// Message ID(s) to delete (repeatable)
        #[arg(long = "id", value_name = "MSG_ID")]
        ids: Vec<i64>,
    },
    /// Forward a message to another chat
    Forward {
        /// Source chat ID; also takes @username or exact name
        #[arg(long)]
        chat: i64,
        /// Message ID to forward
        #[arg(long)]
        id: i64,
        /// Destination chat ID; also takes @username or exact name
        #[arg(long)]
        to: i64,
        /// Destination topic ID (for forum groups)
        #[arg(long)]
        topic: Option<i32>,
    },
    /// Edit a message's text
    Edit {
        /// Chat ID, @username or exact name
        #[arg(long)]
        chat: i64,
        /// Message ID to edit
        #[arg(long)]
        id: i64,
        /// New message text
        #[arg(long, visible_alias = "message")]
        text: String,
    },
    /// Pin a message in a chat
    Pin {
        /// Chat ID, @username or exact name
        #[arg(long)]
        chat: i64,
        /// Message ID to pin
        #[arg(long)]
        id: i64,
        /// Pin silently (no notification)
        #[arg(long)]
        silent: bool,
        /// Pin only for yourself (not visible to others)
        #[arg(long)]
        pm_oneside: bool,
    },
    /// Unpin a message in a chat
    Unpin {
        /// Chat ID, @username or exact name
        #[arg(long)]
        chat: i64,
        /// Message ID to unpin
        #[arg(long)]
        id: i64,
        /// Unpin only for yourself
        #[arg(long)]
        pm_oneside: bool,
    },
    /// Add or remove a reaction from a message
    React {
        /// Chat ID, @username or exact name
        #[arg(long)]
        chat: i64,
        /// Message ID to react to
        #[arg(long = "id", name = "message", visible_aliases = ["msg-id", "message"])]
        msg_id: i64,
        /// Emoji reaction (e.g., "👍", "❤️", "🔥")
        #[arg(long)]
        emoji: String,
        /// Remove the reaction instead of adding it
        #[arg(long)]
        remove: bool,
    },
    /// Download media from a message
    Download {
        /// Chat ID, @username or exact name
        #[arg(long)]
        chat: i64,
        /// Message ID containing media
        #[arg(long = "message", visible_alias = "id")]
        msg_id: i64,
        /// Output path (default: current directory with auto-detected filename)
        #[arg(long, short)]
        dest: Option<String>,
    },
    /// Show the newest messages live from Telegram, without syncing
    Latest {
        /// Chat ID, @username or exact name
        #[arg(long)]
        chat: i64,
        /// Number of messages to fetch
        #[arg(long, default_value = "10")]
        limit: usize,
    },
    /// List a message's inline buttons
    Buttons {
        /// Chat ID, @username or exact name
        #[arg(long)]
        chat: i64,
        /// Message ID
        #[arg(long = "id", visible_alias = "message")]
        msg_id: i64,
    },
    /// Press an inline button on a bot message
    Click {
        /// Chat ID, @username or exact name
        #[arg(long)]
        chat: i64,
        /// Message ID holding the buttons
        #[arg(long = "id", visible_alias = "message")]
        msg_id: i64,
        /// Button index (0-based, from `messages buttons`)
        #[arg(long, required_unless_present = "data", conflicts_with = "data")]
        button: Option<usize>,
        /// Raw callback data as URL-safe base64, instead of --button
        #[arg(long, allow_hyphen_values = true)]
        data: Option<String>,
        /// Wait up to N seconds for the bot's reply
        #[arg(long, value_name = "SECS")]
        wait: Option<u64>,
        /// Download media from the bot's reply (waits 30s unless --wait is set)
        #[arg(long)]
        download: bool,
        /// Output path or directory for --download
        #[arg(long, short, requires = "download")]
        dest: Option<String>,
    },
}

pub async fn run(cli: &Cli, cmd: &MessagesCommand) -> Result<()> {
    let store = Store::open(&cli.store_dir()).await?;

    match cmd {
        MessagesCommand::Fetch {
            chat,
            topic,
            limit,
            no_progress,
        } => {
            // Get oldest message ID we have for this chat
            let oldest_id = store.get_oldest_message_id(*chat, *topic).await?;

            // Requires network access
            let app = App::new(cli).await?;

            let fetched = app
                .backfill_messages_with_progress(
                    *chat,
                    *topic,
                    oldest_id,
                    *limit,
                    !*no_progress && out::stderr_is_terminal(),
                )
                .await?;

            if cli.output.is_json() {
                out::write_json(&serde_json::json!({
                    "chat_id": chat,
                    "topic_id": topic,
                    "offset_id": oldest_id,
                    "fetched": fetched,
                }))?;
            } else {
                if let Some(oid) = oldest_id {
                    println!(
                        "Fetched {} messages older than ID {} from chat {}",
                        fetched, oid, chat
                    );
                } else {
                    println!(
                        "Fetched {} messages from chat {} (no prior messages)",
                        fetched, chat
                    );
                }
                if let Some(tid) = topic {
                    println!("  (topic: {})", tid);
                }
            }
        }
        MessagesCommand::List {
            chat,
            topic,
            limit,
            after,
            before,
            today,
            yesterday,
            ignore_chats,
            ignore_channels,
            stream,
            source,
        } => {
            let bounds =
                resolve_time_bounds(after.as_deref(), before.as_deref(), *today, *yesterday)?;

            let params = store::ListMessagesParams {
                chat_id: *chat,
                topic_id: *topic,
                limit: *limit,
                after: bounds.after,
                before: bounds.before,
                ignore_chats: ignore_chats.clone(),
                ignore_channels: *ignore_channels,
            };
            let (msgs, notes) = list_messages(cli, &store, params, *source).await?;

            if *stream {
                // Stream as JSONL (one JSON object per line)
                for m in &msgs {
                    let obj = serde_json::json!({
                        "id": m.id,
                        "chat_id": m.chat_id,
                        "sender_id": m.sender_id,
                        "from_me": m.from_me,
                        "ts": m.ts.to_rfc3339(),
                        "text": m.text,
                        "media_type": m.media_type,
                        "topic_id": m.topic_id,
                        "reply_to_id": m.reply_to_id,
                    });
                    println!("{}", serde_json::to_string(&obj).unwrap_or_default());
                }
            } else if cli.output.is_json() {
                let mut body = serde_json::json!({ "messages": msgs });
                add_cloud_fields(&mut body, notes.as_deref());
                out::write_json(&body)?;
            } else if cli.output.is_markdown() {
                cli.output.write_titled(&msgs, "Messages")?;
            } else {
                cli.output.write(&msgs)?;
            }
        }
        MessagesCommand::Search {
            query,
            chat,
            topic,
            from,
            limit,
            media_type,
            after,
            before,
            today,
            yesterday,
            ignore_chats,
            ignore_channels,
            global,
            source,
        } => {
            let source = Source::pick(*source, *global, "--global")?;
            let trimmed_query = query.as_deref().map(str::trim).filter(|q| !q.is_empty());
            let bounds =
                resolve_time_bounds(after.as_deref(), before.as_deref(), *today, *yesterday)?;
            let params = store::SearchMessagesParams {
                query: trimmed_query.map(str::to_string),
                chat_id: *chat,
                topic_id: *topic,
                from: *from,
                limit: *limit,
                media_type: media_type.clone(),
                after: bounds.after,
                before: bounds.before,
                ignore_chats: ignore_chats.clone(),
                ignore_channels: *ignore_channels,
            };
            let title = match (trimmed_query, source) {
                (Some(q), Source::Cloud) => format!("Telegram Search Results for \"{}\"", q),
                (Some(q), Source::Local) => format!("Search Results for \"{}\"", q),
                (None, _) => "Search Results".to_string(),
            };

            match source {
                Source::Cloud => {
                    let read = cloud::fetch_messages(cli, &store, &params).await?;
                    if cli.output.is_json() {
                        let mut body = serde_json::json!({
                            "messages": read.messages,
                            "global": true,
                        });
                        add_cloud_fields(&mut body, Some(&read.notes));
                        out::write_json(&body)?;
                    } else if cli.output.is_markdown() {
                        cli.output.write_titled(&read.messages, &title)?;
                    } else {
                        cli.output.write(&read.messages)?;
                        eprintln!("\nSearched on Telegram");
                    }
                }
                Source::Local => {
                    // FTS/LIKE with a query, or filters only without one
                    let msgs = store.search_messages(params).await?;
                    if cli.output.is_json() {
                        out::write_json(&serde_json::json!({
                            "messages": msgs,
                            "fts": store.has_fts(),
                            "global": false,
                        }))?;
                    } else if cli.output.is_markdown() {
                        cli.output.write_titled(&msgs, &title)?;
                    } else {
                        cli.output.write(&msgs)?;
                        if trimmed_query.is_some() && !store.has_fts() {
                            eprintln!("Note: FTS5 not enabled; search is using LIKE (slow).");
                        }
                    }
                }
            }
        }
        MessagesCommand::Context {
            chat,
            id,
            before,
            after,
            source,
        } => {
            let msgs = match Source::pick(*source, false, "")? {
                Source::Local => store.message_context(*chat, *id, *before, *after).await?,
                Source::Cloud => {
                    let app = cloud::connect(cli).await?;
                    let read = cloud::read_context(&app, *chat, *id, *before, *after).await;
                    cloud::finish_messages(app, &store, read).await?.messages
                }
            };

            if cli.output.is_json() {
                out::write_json(&msgs)?;
            } else if cli.output.is_markdown() {
                cli.output
                    .write_titled(&msgs, &format!("Context for Message {}", id))?;
            } else {
                cli.output.write(&msgs)?;
            }
        }
        MessagesCommand::Show { chat, id, source } => {
            let msg = match Source::pick(*source, false, "")? {
                Source::Local => store.get_message(*chat, *id).await?,
                Source::Cloud => {
                    let app = cloud::connect(cli).await?;
                    let read = cloud::read_message(&app, *chat, *id).await;
                    cloud::finish_messages(app, &store, read)
                        .await?
                        .messages
                        .pop()
                }
            };
            match msg {
                Some(m) => {
                    cli.output.write(&m)?;
                }
                None => {
                    anyhow::bail!("Message {} not found in chat {}. The message may have been deleted or the chat needs to be synced.", id, chat);
                }
            }
        }
        MessagesCommand::Delete { chat, ids } => {
            if ids.is_empty() {
                anyhow::bail!("At least one --id is required");
            }

            // Delete requires network access
            let app = App::new(cli).await?;

            let deleted = app.delete_messages(*chat, ids).await?;

            if cli.output.is_json() {
                out::write_json(&serde_json::json!({
                    "deleted": true,
                    "chat_id": chat,
                    "message_ids": ids,
                    "affected_count": deleted,
                }))?;
            } else {
                println!(
                    "Deleted {} message(s) from chat {} (affected: {})",
                    ids.len(),
                    chat,
                    deleted
                );
            }
        }
        MessagesCommand::Forward {
            chat,
            id,
            to,
            topic,
        } => {
            // Forward requires network access
            let app = App::new(cli).await?;

            let new_msg_id = app.forward_message(*chat, *id, *to, *topic).await?;

            if cli.output.is_json() {
                let mut json = serde_json::json!({
                    "forwarded": true,
                    "from_chat": chat,
                    "message_id": id,
                    "to_chat": to,
                    "new_message_id": new_msg_id,
                });
                if let Some(topic_id) = topic {
                    json["to_topic"] = serde_json::json!(topic_id);
                }
                out::write_json(&json)?;
            } else if let Some(topic_id) = topic {
                println!(
                    "Forwarded message {} from {} to {} topic {} (new ID: {})",
                    id, chat, to, topic_id, new_msg_id
                );
            } else {
                println!(
                    "Forwarded message {} from {} to {} (new ID: {})",
                    id, chat, to, new_msg_id
                );
            }
        }
        MessagesCommand::Edit { chat, id, text } => {
            // Edit requires network access
            let app = App::new(cli).await?;

            app.edit_message(*chat, *id, text).await?;

            if cli.output.is_json() {
                out::write_json(&serde_json::json!({
                    "edited": true,
                    "chat_id": chat,
                    "message_id": id,
                }))?;
            } else {
                println!("Edited message {} in chat {}", id, chat);
            }
        }
        MessagesCommand::Pin {
            chat,
            id,
            silent,
            pm_oneside,
        } => {
            // Pin requires network access
            let app = App::new(cli).await?;

            app.pin_message(*chat, *id, *silent, *pm_oneside).await?;

            if cli.output.is_json() {
                out::write_json(&serde_json::json!({
                    "pinned": true,
                    "chat_id": chat,
                    "message_id": id,
                }))?;
            } else {
                println!("Pinned message {} in chat {}", id, chat);
            }
        }
        MessagesCommand::Unpin {
            chat,
            id,
            pm_oneside,
        } => {
            // Unpin requires network access
            let app = App::new(cli).await?;

            app.unpin_message(*chat, *id, *pm_oneside).await?;

            if cli.output.is_json() {
                out::write_json(&serde_json::json!({
                    "unpinned": true,
                    "chat_id": chat,
                    "message_id": id,
                }))?;
            } else {
                println!("Unpinned message {} in chat {}", id, chat);
            }
        }
        MessagesCommand::Export { .. } => {
            anyhow::bail!("Export command is not yet implemented");
        }
        MessagesCommand::React {
            chat,
            msg_id,
            emoji,
            remove,
        } => {
            // React requires network access
            let app = App::new(cli).await?;

            app.send_reaction(*chat, *msg_id, emoji, *remove).await?;

            if cli.output.is_json() {
                out::write_json(&serde_json::json!({
                    "success": true,
                    "chat_id": chat,
                    "message_id": msg_id,
                    "emoji": emoji,
                    "removed": remove,
                }))?;
            } else if *remove {
                println!(
                    "Removed reaction {} from message {} in chat {}",
                    emoji, msg_id, chat
                );
            } else {
                println!(
                    "Added reaction {} to message {} in chat {}",
                    emoji, msg_id, chat
                );
            }
        }
        MessagesCommand::Download { chat, msg_id, dest } => {
            // Download requires network access
            let app = App::new(cli).await?;

            let result = app.download_media(*chat, *msg_id, dest.as_deref()).await?;

            if cli.output.is_json() {
                out::write_json(&serde_json::json!({
                    "success": true,
                    "chat_id": chat,
                    "message_id": msg_id,
                    "path": result.path,
                    "media_type": result.media_type,
                    "size": result.size,
                }))?;
            } else {
                println!("Downloaded {} to {}", result.media_type, result.path);
                println!("Size: {} bytes", result.size);
            }
        }
        MessagesCommand::Latest { chat, limit } => {
            let app = App::new(cli).await?;
            let msgs = app.latest_messages(*chat, *limit).await?;

            if cli.output.is_json() {
                out::write_json(&serde_json::json!({
                    "chat_id": chat,
                    "messages": msgs,
                }))?;
            } else if cli.output.is_markdown() {
                cli.output
                    .write_titled(&msgs, &format!("Latest Messages in {}", chat))?;
            } else if msgs.is_empty() {
                println!("No messages in chat {}", chat);
            } else {
                cli.output.write(&msgs)?;
            }
        }
        MessagesCommand::Buttons { chat, msg_id } => {
            let app = App::new(cli).await?;
            let buttons = app.message_buttons(*chat, *msg_id).await?;

            if cli.output.is_json() {
                out::write_json(&serde_json::json!({
                    "chat_id": chat,
                    "message_id": msg_id,
                    "buttons": buttons,
                }))?;
            } else if cli.output.is_markdown() {
                cli.output
                    .write_titled(&buttons, &format!("Buttons on Message {}", msg_id))?;
            } else if buttons.is_empty() {
                println!("No inline buttons on message {} in chat {}", msg_id, chat);
            } else {
                print_buttons(&buttons);
            }
        }
        MessagesCommand::Click {
            chat,
            msg_id,
            button,
            data,
            wait,
            download,
            dest,
        } => {
            let target = match (button, data) {
                (_, Some(d)) => ClickTarget::Data(d),
                (Some(i), None) => ClickTarget::Index(*i),
                (None, None) => anyhow::bail!("Pass --button <index> or --data <base64>"),
            };
            let app = App::new(cli).await?;
            let outcome = app
                .click_button(ClickParams {
                    chat_id: *chat,
                    msg_id: *msg_id,
                    target,
                    wait: *wait,
                    download: *download,
                    dest: dest.as_deref(),
                })
                .await?;

            if cli.output.is_json() {
                out::write_json(&outcome)?;
            } else {
                print_click(&outcome, *download || wait.is_some());
            }
        }
    }
    Ok(())
}

/// Text table for `messages buttons`. Callback buttons show the base64
/// payload for `click --data`, with the decoded text when printable.
fn print_buttons(buttons: &[ButtonInfo]) {
    println!("{:<4} {:<13} {:<32} DATA / URL", "IDX", "KIND", "TEXT");
    for b in buttons {
        let extra = match (&b.url, &b.data, &b.data_text) {
            (Some(u), _, _) => u.clone(),
            (None, Some(d), Some(t)) => format!("{d}  ({t})"),
            (None, Some(d), None) => d.clone(),
            (None, None, Some(t)) => t.clone(),
            (None, None, None) => String::new(),
        };
        println!(
            "{:<4} {:<13} {:<32} {}",
            b.index,
            b.kind.as_str(),
            out::truncate(&b.text, 30),
            extra
        );
    }
}

fn print_click(outcome: &ClickOutcome, waited: bool) {
    println!(
        "Pressed button on message {} in chat {}",
        outcome.message_id, outcome.chat_id
    );
    if !outcome.answered {
        println!("The bot did not answer in time; the press was still delivered.");
    }
    if let Some(m) = &outcome.message {
        let label = if outcome.alert {
            "Bot alert"
        } else {
            "Bot answer"
        };
        println!("{}: {}", label, m);
    }
    if let Some(u) = &outcome.url {
        println!("URL: {}", u);
    }
    for m in &outcome.new_messages {
        let media = if m.media { " [media]" } else { "" };
        println!(
            "New message {}{}: {}",
            m.id,
            media,
            out::truncate(&m.text.replace('\n', " "), 120)
        );
    }
    for p in &outcome.downloaded {
        println!("Downloaded: {}", p);
    }
    if waited && outcome.new_messages.is_empty() {
        println!("No reply from the bot within the wait window.");
    }
}

/// Read a message list, oldest first. The second value holds a cloud read's
/// notes on what it could not cover, and is `None` for a local read.
pub(crate) async fn list_messages(
    cli: &Cli,
    store: &Store,
    params: store::ListMessagesParams,
    source: Option<Source>,
) -> Result<(Vec<store::Message>, Option<Vec<String>>)> {
    match Source::pick(source, false, "")? {
        Source::Local => Ok((store.list_messages(params).await?, None)),
        Source::Cloud => {
            let params = store::SearchMessagesParams::from_list(params);
            let mut read = cloud::fetch_messages(cli, store, &params).await?;
            read.messages.reverse();
            Ok((read.messages, Some(read.notes)))
        }
    }
}

/// Mark a JSON body as a cloud read, and whether it covers everything asked.
/// Local bodies keep their shape.
pub(crate) fn add_cloud_fields(body: &mut serde_json::Value, notes: Option<&[String]>) {
    if let Some(notes) = notes {
        body["source"] = serde_json::json!("cloud");
        body["complete"] = serde_json::json!(notes.is_empty());
        body["notes"] = serde_json::json!(notes);
    }
}

struct TimeBounds {
    after: Option<DateTime<Utc>>,
    before: Option<DateTime<Utc>>,
}

fn resolve_time_bounds(
    after: Option<&str>,
    before: Option<&str>,
    today: bool,
    yesterday: bool,
) -> Result<TimeBounds> {
    let mut after_ts = after.map(parse_time).transpose()?;
    let mut before_ts = before.map(parse_time).transpose()?;
    if today && after_ts.is_none() {
        after_ts = Some(parse_time("today")?);
    } else if yesterday {
        if after_ts.is_none() {
            after_ts = Some(parse_time("yesterday")?);
        }
        if before_ts.is_none() {
            before_ts = Some(parse_time("today")?);
        }
    }
    Ok(TimeBounds {
        after: after_ts,
        before: before_ts,
    })
}

/// When `date` begins in `zone`. Where a clock change skips midnight, the day
/// begins at the first hour that exists.
pub(crate) fn start_of_day<Z: chrono::TimeZone>(
    zone: &Z,
    date: chrono::NaiveDate,
) -> Result<DateTime<Utc>> {
    (0..24)
        .filter_map(|hour| date.and_hms_opt(hour, 0, 0))
        .find_map(|time| zone.from_local_datetime(&time).earliest())
        .map(|time| time.with_timezone(&Utc))
        .ok_or_else(|| anyhow::anyhow!("{date} has no valid start in the local time zone"))
}

fn parse_time(s: &str) -> Result<DateTime<Utc>> {
    use chrono::{Duration, Local, TimeZone};

    let s_lower = s.to_lowercase();

    // Handle relative time expressions
    if s_lower == "today" {
        return start_of_day(&Local, Local::now().date_naive());
    }

    if s_lower == "yesterday" {
        return start_of_day(&Local, Local::now().date_naive() - Duration::days(1));
    }

    // Handle "N days ago", "N weeks ago", "N months ago", "N hours ago"
    if s_lower.ends_with(" ago") {
        let parts: Vec<&str> = s_lower
            .trim_end_matches(" ago")
            .split_whitespace()
            .collect();
        if parts.len() == 2 {
            if let Ok(n) = parts[0].parse::<i64>() {
                let unit = parts[1].trim_end_matches('s'); // Remove plural 's'
                let duration = match unit {
                    "second" => Duration::seconds(n),
                    "minute" => Duration::minutes(n),
                    "hour" => Duration::hours(n),
                    "day" => Duration::days(n),
                    "week" => Duration::weeks(n),
                    "month" => Duration::days(n * 30), // Approximate
                    "year" => Duration::days(n * 365), // Approximate
                    _ => {
                        anyhow::bail!(
                            "Unknown time unit '{}'. Use: seconds, minutes, hours, days, weeks, months, years",
                            parts[1]
                        );
                    }
                };
                return Ok(chrono::Utc::now() - duration);
            }
        }

        // Handle "a week ago", "an hour ago"
        if parts.len() == 2 && (parts[0] == "a" || parts[0] == "an") {
            let unit = parts[1].trim_end_matches('s');
            let duration = match unit {
                "second" => Duration::seconds(1),
                "minute" => Duration::minutes(1),
                "hour" => Duration::hours(1),
                "day" => Duration::days(1),
                "week" => Duration::weeks(1),
                "month" => Duration::days(30),
                "year" => Duration::days(365),
                _ => {
                    anyhow::bail!(
                        "Unknown time unit '{}'. Use: second, minute, hour, day, week, month, year",
                        parts[1]
                    );
                }
            };
            return Ok(chrono::Utc::now() - duration);
        }
    }

    // Try RFC3339 first
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Ok(dt.with_timezone(&chrono::Utc));
    }

    // Try YYYY-MM-DD
    if let Ok(d) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        let dt = d.and_hms_opt(0, 0, 0).unwrap().and_utc();
        return Ok(dt);
    }

    // Try YYYY-MM-DD HH:MM:SS
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S") {
        return Ok(Local
            .from_local_datetime(&dt)
            .unwrap()
            .with_timezone(&chrono::Utc));
    }

    // Try YYYY-MM-DD HH:MM
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M") {
        return Ok(Local
            .from_local_datetime(&dt)
            .unwrap()
            .with_timezone(&chrono::Utc));
    }

    anyhow::bail!(
        "Invalid time format: '{}'. Supported formats:\n  \
         - RFC3339: 2024-01-15T10:30:00Z\n  \
         - Date: 2024-01-15\n  \
         - DateTime: 2024-01-15 10:30:00\n  \
         - Relative: today, yesterday, 1 week ago, 3 days ago, 2 hours ago",
        s
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{FixedOffset, Local, NaiveDate};

    #[test]
    fn days_start_at_local_midnight() -> Result<()> {
        let date = NaiveDate::from_ymd_opt(2026, 12, 30).expect("valid date");
        for (offset_hours, expected) in [
            (1, "2026-12-29T23:00:00Z"),
            (0, "2026-12-30T00:00:00Z"),
            (-5, "2026-12-30T05:00:00Z"),
        ] {
            let zone = FixedOffset::east_opt(offset_hours * 3600).expect("valid offset");
            assert_eq!(
                start_of_day(&zone, date)?,
                expected.parse::<DateTime<Utc>>()?
            );
        }
        let today = parse_time("today")?.with_timezone(&Local);
        assert_eq!(today.format("%H:%M:%S").to_string(), "00:00:00");
        Ok(())
    }
}
