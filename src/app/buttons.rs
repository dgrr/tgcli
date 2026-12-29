//! Inline keyboards: list a message's buttons, press a callback button with
//! `messages.getBotCallbackAnswer`, and read the newest messages of a chat
//! straight from Telegram.
//!
//! grammers exposes received buttons through `Message::reply_markup()` but has
//! no high-level click, so the press goes through the raw API. This lets the
//! CLI drive bots that answer with inline keyboards, such as search bots that
//! send a file when a result is tapped.

use crate::app::App;
use anyhow::{Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use grammers_client::message::Message;
use grammers_session::types::{PeerId, PeerRef};
use grammers_tl_types as tl;
use serde::Serialize;
use std::time::{Duration, Instant};

/// How long `click` waits for a follow-up when only `--download` is given.
const DEFAULT_WAIT_SECS: u64 = 30;
/// Pause between polls while waiting for a follow-up.
const POLL_INTERVAL: Duration = Duration::from_millis(1500);
/// Messages read per poll, so several quick follow-ups are not missed.
const POLL_WINDOW: usize = 50;

/// One inline keyboard button, flattened across rows.
///
/// Every field is always serialized: the text table takes its columns from
/// the first row, so skipping empty fields would hide them for later rows.
#[derive(Debug, Clone, Serialize)]
pub struct ButtonInfo {
    /// 0-based index across all rows, for `messages click --button`.
    pub index: usize,
    pub row: usize,
    pub col: usize,
    pub text: String,
    pub kind: ButtonKind,
    /// Callback payload as URL-safe base64, for `messages click --data`.
    pub data: Option<String>,
    /// Callback payload as text when it is printable UTF-8, or the inline
    /// query of a switch-inline button.
    pub data_text: Option<String>,
    /// Target of a url or webview button.
    pub url: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ButtonKind {
    Callback,
    Url,
    Webview,
    SwitchInline,
    Other,
}

impl ButtonKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ButtonKind::Callback => "callback",
            ButtonKind::Url => "url",
            ButtonKind::Webview => "webview",
            ButtonKind::SwitchInline => "switch_inline",
            ButtonKind::Other => "other",
        }
    }
}

/// A message read live from Telegram.
#[derive(Debug, Clone, Serialize)]
pub struct LiveMessage {
    pub id: i64,
    pub ts: chrono::DateTime<chrono::Utc>,
    pub sender_id: Option<i64>,
    pub from_me: bool,
    pub buttons: bool,
    pub media: bool,
    pub text: String,
}

impl LiveMessage {
    fn from_message(m: &Message) -> Self {
        LiveMessage {
            id: i64::from(m.id()),
            ts: crate::tg::to_chrono(m.date()),
            sender_id: m.sender_id().map(|p| p.bare_id_unchecked()),
            from_me: m.outgoing(),
            buttons: m.reply_markup().is_some(),
            media: m.media().is_some(),
            text: m.text().to_string(),
        }
    }
}

/// What to press, and what to do after.
pub struct ClickParams<'a> {
    pub chat_id: i64,
    pub msg_id: i64,
    pub target: ClickTarget<'a>,
    /// Seconds to wait for the bot's follow-up; `None` means do not wait
    /// unless `download` is set.
    pub wait: Option<u64>,
    pub download: bool,
    pub dest: Option<&'a str>,
}

pub enum ClickTarget<'a> {
    /// Index from `messages buttons`.
    Index(usize),
    /// Raw callback payload as URL-safe base64.
    Data(&'a str),
}

/// Result of pressing a button.
#[derive(Debug, Clone, Serialize)]
pub struct ClickOutcome {
    pub chat_id: i64,
    pub message_id: i64,
    /// False when the bot did not answer in time (`BOT_RESPONSE_TIMEOUT`).
    /// The press was still delivered.
    pub answered: bool,
    /// Toast or alert text from the bot.
    pub message: Option<String>,
    /// URL the answer points to.
    pub url: Option<String>,
    /// Whether the answer is an alert rather than a toast.
    pub alert: bool,
    /// Messages from the bot that arrived after the press, oldest first.
    pub new_messages: Vec<LiveMessage>,
    /// Paths of files downloaded from `new_messages`.
    pub downloaded: Vec<String>,
}

/// Flatten an inline keyboard into a list of buttons. Other markups (reply
/// keyboards, force reply) have nothing to press and give an empty list.
fn extract_buttons(markup: &tl::enums::ReplyMarkup) -> Vec<ButtonInfo> {
    use tl::enums::InlineButtonType as T;

    let tl::enums::ReplyMarkup::ReplyInlineMarkup(inline) = markup else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (row, tl::enums::KeyboardInlineButtonRow::Row(r)) in inline.rows.iter().enumerate() {
        for (col, tl::enums::KeyboardInlineButton::Button(b)) in r.buttons.iter().enumerate() {
            let (kind, data, data_text, url) = match &b.r#type {
                T::Callback(c) => (
                    ButtonKind::Callback,
                    Some(URL_SAFE_NO_PAD.encode(&c.data)),
                    printable(&c.data),
                    None,
                ),
                T::Url(u) => (ButtonKind::Url, None, None, Some(u.url.clone())),
                T::WebView(w) => (ButtonKind::Webview, None, None, Some(w.url.clone())),
                T::SwitchInline(s) => (ButtonKind::SwitchInline, None, Some(s.query.clone()), None),
                _ => (ButtonKind::Other, None, None, None),
            };
            out.push(ButtonInfo {
                index: out.len(),
                row,
                col,
                text: b.text.clone(),
                kind,
                data,
                data_text,
                url,
            });
        }
    }
    out
}

/// The payload as text, when it is UTF-8 with no control characters.
fn printable(data: &[u8]) -> Option<String> {
    std::str::from_utf8(data)
        .ok()
        .filter(|s| !s.chars().any(char::is_control))
        .map(str::to_string)
}

/// The callback payload of button `idx`, or an error saying why it cannot be
/// pressed.
fn callback_data(markup: &tl::enums::ReplyMarkup, idx: usize) -> Result<Vec<u8>> {
    use tl::enums::InlineButtonType as T;

    let tl::enums::ReplyMarkup::ReplyInlineMarkup(inline) = markup else {
        anyhow::bail!("Message has no inline buttons");
    };
    let buttons: Vec<&tl::types::KeyboardInlineButton> = inline
        .rows
        .iter()
        .flat_map(|tl::enums::KeyboardInlineButtonRow::Row(r)| r.buttons.iter())
        .map(|tl::enums::KeyboardInlineButton::Button(b)| b)
        .collect();
    let b = buttons.get(idx).ok_or_else(|| {
        anyhow::anyhow!(
            "Button index {} out of range (message has {} buttons)",
            idx,
            buttons.len()
        )
    })?;
    match &b.r#type {
        T::Callback(c) if c.requires_password => anyhow::bail!(
            "Button {} ('{}') needs your 2FA password, which tgcli does not support",
            idx,
            b.text
        ),
        T::Callback(c) => Ok(c.data.clone()),
        T::Url(tl::types::InlineButtonTypeUrl { url })
        | T::WebView(tl::types::InlineButtonTypeWebView { url }) => anyhow::bail!(
            "Button {} ('{}') opens a link, not a callback: {}",
            idx,
            b.text,
            url
        ),
        _ => anyhow::bail!("Button {} ('{}') is not a callback button", idx, b.text),
    }
}

pub(crate) fn msg_id_i32(msg_id: i64) -> Result<i32> {
    i32::try_from(msg_id).with_context(|| format!("Message ID {} is out of range", msg_id))
}

impl App {
    /// Fetch one message straight from Telegram, so its live buttons and
    /// media are available. `None` if it does not exist.
    pub(crate) async fn fetch_message(
        &self,
        peer_ref: PeerRef,
        msg_id: i64,
    ) -> Result<Option<Message>> {
        let id = msg_id_i32(msg_id)?;
        let mut found = self
            .tg
            .client
            .get_messages_by_id(peer_ref, &[id])
            .await
            .with_context(|| format!("Failed to fetch message {}", msg_id))?;
        Ok(found.pop().flatten())
    }

    async fn require_message(
        &self,
        peer_ref: PeerRef,
        chat_id: i64,
        msg_id: i64,
    ) -> Result<Message> {
        self.fetch_message(peer_ref, msg_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Message {} not found in chat {}", msg_id, chat_id))
    }

    /// The newest messages of a chat, newest first, read from Telegram
    /// without touching the local database.
    pub async fn latest_messages(&self, chat_id: i64, limit: usize) -> Result<Vec<LiveMessage>> {
        let peer_ref = self.resolve_peer_ref(chat_id).await?;
        let mut it = self.tg.client.iter_messages(peer_ref).limit(limit);
        let mut out = Vec::new();
        while let Some(m) = it
            .next()
            .await
            .with_context(|| format!("Failed to read messages in chat {}", chat_id))?
        {
            out.push(LiveMessage::from_message(&m));
        }
        Ok(out)
    }

    /// The inline buttons of a message. Empty if it has none.
    pub async fn message_buttons(&self, chat_id: i64, msg_id: i64) -> Result<Vec<ButtonInfo>> {
        let peer_ref = self.resolve_peer_ref(chat_id).await?;
        let msg = self.require_message(peer_ref, chat_id, msg_id).await?;
        Ok(msg
            .reply_markup()
            .map(|m| extract_buttons(&m))
            .unwrap_or_default())
    }

    /// Id of the newest message in the chat, or 0 if it is empty.
    async fn top_message_id(&self, peer_ref: PeerRef) -> Result<i32> {
        let mut it = self.tg.client.iter_messages(peer_ref).limit(1);
        Ok(it.next().await?.map(|m| m.id()).unwrap_or(0))
    }

    /// Poll for messages newer than `baseline` until some arrive or the
    /// timeout passes. With `sender` set, only that sender's messages count,
    /// so in a busy group someone else's message is not taken for the bot's
    /// reply. Oldest first; empty if nothing arrived.
    async fn wait_for_new_messages(
        &self,
        peer_ref: PeerRef,
        baseline: i32,
        timeout: Duration,
        sender: Option<PeerId>,
    ) -> Result<Vec<Message>> {
        let deadline = Instant::now() + timeout;
        loop {
            let mut it = self.tg.client.iter_messages(peer_ref).limit(POLL_WINDOW);
            let mut newer = Vec::new();
            while let Some(m) = it.next().await? {
                if m.id() <= baseline {
                    break;
                }
                if sender.is_none() || m.sender_id() == sender {
                    newer.push(m);
                }
            }
            if !newer.is_empty() {
                newer.reverse();
                return Ok(newer);
            }
            if Instant::now() >= deadline {
                return Ok(Vec::new());
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    /// Press an inline callback button, then optionally wait for the bot's
    /// follow-up and download its media.
    pub async fn click_button(&self, params: ClickParams<'_>) -> Result<ClickOutcome> {
        let ClickParams {
            chat_id,
            msg_id,
            target,
            wait,
            download,
            dest,
        } = params;
        let peer_ref = self.resolve_peer_ref(chat_id).await?;

        // Fetch the message even for --data: it checks the ID exists and
        // gives the sender to filter the follow-up by.
        let origin = self.require_message(peer_ref, chat_id, msg_id).await?;
        let origin_sender = origin.sender_id();

        let data = match target {
            ClickTarget::Data(b64) => URL_SAFE_NO_PAD
                .decode(b64.trim())
                .context("Invalid --data: expected URL-safe base64 without padding")?,
            ClickTarget::Index(idx) => {
                let markup = origin
                    .reply_markup()
                    .ok_or_else(|| anyhow::anyhow!("Message {} has no inline buttons", msg_id))?;
                callback_data(&markup, idx)?
            }
        };

        let baseline = self.top_message_id(peer_ref).await?;

        let request = tl::functions::messages::GetBotCallbackAnswer {
            game: false,
            peer: peer_ref.into(),
            msg_id: msg_id_i32(msg_id)?,
            data: Some(data),
            password: None,
        };
        // A bot doing slow work (fetching a file) often misses Telegram's
        // window for answering the callback, but still acts on the press, so
        // a timeout is not a failure.
        let answer = match self.tg.client.invoke(&request).await {
            Ok(tl::enums::messages::BotCallbackAnswer::Answer(a)) => Some(a),
            Err(e) if e.is("BOT_RESPONSE_TIMEOUT") => None,
            Err(e) => {
                return Err(anyhow::Error::new(e).context(format!(
                    "Failed to press button on message {} in chat {}",
                    msg_id, chat_id
                )))
            }
        };

        let mut outcome = ClickOutcome {
            chat_id,
            message_id: msg_id,
            answered: answer.is_some(),
            message: answer.as_ref().and_then(|a| a.message.clone()),
            url: answer.as_ref().and_then(|a| a.url.clone()),
            alert: answer.as_ref().is_some_and(|a| a.alert),
            new_messages: Vec::new(),
            downloaded: Vec::new(),
        };

        if download || wait.is_some() {
            let secs = wait.unwrap_or(DEFAULT_WAIT_SECS);
            let newer = self
                .wait_for_new_messages(peer_ref, baseline, Duration::from_secs(secs), origin_sender)
                .await?;
            for m in &newer {
                if download && m.media().is_some() {
                    let r = self
                        .download_media(chat_id, i64::from(m.id()), dest)
                        .await?;
                    outcome.downloaded.push(r.path);
                }
            }
            outcome.new_messages = newer.iter().map(LiveMessage::from_message).collect();
        }

        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inline(rows: Vec<Vec<(&str, tl::enums::InlineButtonType)>>) -> tl::enums::ReplyMarkup {
        tl::types::ReplyInlineMarkup {
            force_reply: false,
            rows: rows
                .into_iter()
                .map(|row| {
                    tl::types::KeyboardInlineButtonRow {
                        buttons: row
                            .into_iter()
                            .map(|(text, r#type)| {
                                tl::types::KeyboardInlineButton {
                                    style: None,
                                    text: text.to_string(),
                                    r#type,
                                }
                                .into()
                            })
                            .collect(),
                    }
                    .into()
                })
                .collect(),
        }
        .into()
    }

    fn callback(data: &[u8], requires_password: bool) -> tl::enums::InlineButtonType {
        tl::types::InlineButtonTypeCallback {
            requires_password,
            data: data.to_vec(),
        }
        .into()
    }

    fn url(u: &str) -> tl::enums::InlineButtonType {
        tl::types::InlineButtonTypeUrl { url: u.to_string() }.into()
    }

    #[test]
    fn flattens_rows_with_running_index() {
        let markup = inline(vec![
            vec![
                ("A", callback(b"a:1", false)),
                ("Site", url("https://example.com")),
            ],
            vec![("Raw", callback(&[0, 1, 2], false))],
        ]);
        let b = extract_buttons(&markup);
        assert_eq!(b.len(), 3);
        assert_eq!((b[1].index, b[1].row, b[1].col), (1, 0, 1));
        assert_eq!((b[2].index, b[2].row, b[2].col), (2, 1, 0));
        assert_eq!(b[0].kind, ButtonKind::Callback);
        assert_eq!(b[0].data_text.as_deref(), Some("a:1"));
        assert_eq!(
            URL_SAFE_NO_PAD
                .decode(b[0].data.as_deref().unwrap())
                .unwrap(),
            b"a:1"
        );
        assert_eq!(b[1].kind, ButtonKind::Url);
        assert_eq!(b[1].url.as_deref(), Some("https://example.com"));
        assert_eq!(b[2].data_text, None, "control bytes are not printable");
    }

    #[test]
    fn callback_data_picks_by_index_and_refuses_others() {
        let markup = inline(vec![
            vec![
                ("A", callback(b"a", false)),
                ("Site", url("https://example.com")),
            ],
            vec![("Locked", callback(b"x", true))],
        ]);
        assert_eq!(callback_data(&markup, 0).unwrap(), b"a");
        let err = callback_data(&markup, 1).unwrap_err().to_string();
        assert!(err.contains("https://example.com"), "{err}");
        let err = callback_data(&markup, 2).unwrap_err().to_string();
        assert!(err.contains("2FA"), "{err}");
        let err = callback_data(&markup, 3).unwrap_err().to_string();
        assert!(err.contains("out of range"), "{err}");
    }
}
