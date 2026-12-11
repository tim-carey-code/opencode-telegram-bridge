//! Telegram Bot API client (long polling) and message helpers.

use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::config::{Secret, TelegramConfig};
use crate::markdown;

/// Telegram's limit for one text message, in UTF-16 code units.
pub const MAX_MESSAGE_LEN: usize = 4096;
/// Markdown source per message, leaving room for the HTML tags it renders to.
const MARKDOWN_CHUNK_LEN: usize = 3500;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("cannot reach Telegram: {0}")]
    Transport(String),
    #[error("Telegram API error {code}: {description}")]
    Api {
        code: i64,
        description: String,
        retry_after: Option<u64>,
    },
}

impl Error {
    pub fn code(&self) -> Option<i64> {
        match self {
            Error::Api { code, .. } => Some(*code),
            _ => None,
        }
    }
}

/// Decode each update on its own. One that doesn't decode is logged and becomes an empty update with its ID, so
/// the offset still moves past it instead of the same batch coming back for ever.
fn decode_updates(raw: Vec<Value>) -> Vec<Update> {
    raw.into_iter()
        .filter_map(|v| {
            let id = v.get("update_id").and_then(Value::as_i64)?;
            Some(serde_json::from_value::<Update>(v).unwrap_or_else(|e| {
                tracing::warn!(update_id = id, "skipping an update that could not be decoded: {e}");
                Update {
                    update_id: id,
                    message: None,
                    callback_query: None,
                }
            }))
        })
        .collect()
}

fn transport(e: reqwest::Error) -> Error {
    // The request URL contains the bot token, so never let it into an error message.
    Error::Transport(e.without_url().to_string())
}

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    api_base: String,
    token: Secret,
    poll_timeout: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Update {
    pub update_id: i64,
    pub message: Option<Message>,
    pub callback_query: Option<CallbackQuery>,
}

/// A tap on an inline keyboard button.
#[derive(Debug, Clone, Deserialize)]
pub struct CallbackQuery {
    pub id: String,
    pub from: User,
    /// The message with the keyboard (absent when it is too old for Telegram to include).
    pub message: Option<CardMessage>,
    pub data: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CardMessage {
    pub message_id: i64,
    pub chat: Chat,
}

/// One inline keyboard button: its label and its `callback_data` (at most 64 bytes).
pub type Button = (String, String);

#[derive(Debug, Clone, Deserialize)]
pub struct Message {
    pub message_id: i64,
    pub from: Option<User>,
    pub chat: Chat,
    pub text: Option<String>,
    /// The message this one replies to (only its sender is read).
    pub reply_to_message: Option<Box<RepliedTo>>,
    /// Text sent with a photo or file.
    pub caption: Option<String>,
    /// Set on each message of an album; the parts arrive as separate updates.
    pub media_group_id: Option<String>,
    /// A photo, in several sizes (smallest first).
    pub photo: Option<Vec<PhotoSize>>,
    pub document: Option<Document>,
    /// Kinds of media the bridge refuses. Only their presence matters.
    #[serde(flatten)]
    pub unsupported: UnsupportedMedia,
}

impl Message {
    /// Whether the message carries a photo or file the bridge may accept.
    pub fn has_attachment(&self) -> bool {
        self.photo.is_some() || self.document.is_some()
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct UnsupportedMedia {
    // A GIF arrives as `animation` plus a `document`; it is refused as an animation.
    animation: Option<serde::de::IgnoredAny>,
    audio: Option<serde::de::IgnoredAny>,
    video: Option<serde::de::IgnoredAny>,
    video_note: Option<serde::de::IgnoredAny>,
    voice: Option<serde::de::IgnoredAny>,
    sticker: Option<serde::de::IgnoredAny>,
    contact: Option<serde::de::IgnoredAny>,
    location: Option<serde::de::IgnoredAny>,
    poll: Option<serde::de::IgnoredAny>,
}

impl UnsupportedMedia {
    /// A short name for the refused kind, if the message has one.
    pub fn kind(&self) -> Option<&'static str> {
        [
            (self.animation.is_some(), "animations (GIFs)"),
            (self.audio.is_some(), "audio files"),
            (self.video.is_some(), "videos"),
            (self.video_note.is_some(), "video messages"),
            (self.voice.is_some(), "voice messages"),
            (self.sticker.is_some(), "stickers"),
            (self.contact.is_some(), "contacts"),
            (self.location.is_some(), "locations"),
            (self.poll.is_some(), "polls"),
        ]
        .into_iter()
        .find_map(|(present, name)| present.then_some(name))
    }
}

#[derive(Debug, Clone, Deserialize, serde::Serialize, PartialEq, Eq)]
pub struct PhotoSize {
    pub file_id: String,
    pub width: i64,
    pub height: i64,
    pub file_size: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, serde::Serialize, PartialEq, Eq)]
pub struct Document {
    pub file_id: String,
    /// The sender's name for the file. Never used as a path.
    pub file_name: Option<String>,
    pub mime_type: Option<String>,
    pub file_size: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct FileInfo {
    file_path: Option<String>,
    file_size: Option<u64>,
}

/// Why a file could not be fetched from Telegram.
#[derive(Debug, thiserror::Error)]
pub enum DownloadError {
    #[error("it is larger than {0} bytes")]
    TooLarge(u64),
    #[error(transparent)]
    Telegram(#[from] Error),
}

#[derive(Debug, Clone, Deserialize)]
pub struct RepliedTo {
    pub message_id: i64,
    pub from: Option<User>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct User {
    pub id: i64,
    #[serde(default)]
    pub is_bot: bool,
    pub username: Option<String>,
    #[serde(default)]
    pub first_name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Chat {
    pub id: i64,
    #[serde(rename = "type")]
    pub kind: String,
}

fn keyboard(rows: &[Vec<Button>]) -> Value {
    let rows: Vec<Vec<Value>> = rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|(text, data)| json!({ "text": text, "callback_data": data }))
                .collect()
        })
        .collect();
    json!({ "inline_keyboard": rows })
}

#[derive(Debug, Deserialize)]
struct Envelope<T> {
    ok: bool,
    result: Option<T>,
    error_code: Option<i64>,
    description: Option<String>,
    parameters: Option<Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WebhookInfo {
    pub url: String,
}

impl Client {
    pub fn new(cfg: &TelegramConfig) -> Result<Self, Error> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(transport)?;
        Ok(Self {
            http,
            api_base: cfg.api_base.clone(),
            token: cfg.token.clone(),
            poll_timeout: cfg.poll_timeout_secs,
        })
    }

    async fn call<T: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        body: Value,
        timeout: Duration,
    ) -> Result<T, Error> {
        let url = format!("{}/bot{}/{}", self.api_base, self.token.expose(), method);
        let resp = self
            .http
            .post(url)
            .json(&body)
            .timeout(timeout)
            .send()
            .await
            .map_err(transport)?;
        Self::result(resp).await
    }

    /// The result of a Bot API response, or its error.
    async fn result<T: serde::de::DeserializeOwned>(resp: reqwest::Response) -> Result<T, Error> {
        let env: Envelope<T> = resp.json().await.map_err(transport)?;
        if env.ok
            && let Some(result) = env.result
        {
            return Ok(result);
        }
        Err(Error::Api {
            code: env.error_code.unwrap_or(0),
            description: env.description.unwrap_or_else(|| "unknown error".into()),
            retry_after: env
                .parameters
                .as_ref()
                .and_then(|p| p.get("retry_after"))
                .and_then(Value::as_u64),
        })
    }

    pub async fn get_me(&self) -> Result<User, Error> {
        self.call("getMe", json!({}), Duration::from_secs(20)).await
    }

    /// Delete the command menus other programs (or an older version of this one) registered in the broad scopes, so
    /// the default menu is the one that shows.
    pub async fn clear_commands(&self) -> Result<(), Error> {
        for scope in ["all_private_chats", "all_group_chats", "all_chat_administrators"] {
            self.call::<Value>(
                "deleteMyCommands",
                json!({ "scope": { "type": scope } }),
                Duration::from_secs(20),
            )
            .await?;
        }
        Ok(())
    }

    /// Set a command menu: the default one (everyone, groups included), or, with `chat`, the one that shows only in
    /// that chat (it wins over the default there). A menu is cosmetic: who may run what is checked when a command runs.
    pub async fn set_commands(&self, commands: &[(&str, &str)], chat: Option<i64>) -> Result<(), Error> {
        let list: Vec<Value> = commands
            .iter()
            .map(|(c, d)| json!({ "command": c, "description": d }))
            .collect();
        let mut body = json!({ "commands": list });
        if let Some(chat_id) = chat {
            body["scope"] = json!({ "type": "chat", "chat_id": chat_id });
        }
        self.call::<Value>("setMyCommands", body, Duration::from_secs(20))
            .await
            .map(|_| ())
    }

    pub async fn get_webhook_info(&self) -> Result<WebhookInfo, Error> {
        self.call("getWebhookInfo", json!({}), Duration::from_secs(20)).await
    }

    /// Long-poll for message updates after `offset`.
    pub async fn get_updates(&self, offset: i64) -> Result<Vec<Update>, Error> {
        let body = json!({
            "offset": offset,
            "timeout": self.poll_timeout,
            "allowed_updates": ["message", "callback_query"],
        });
        let raw: Vec<Value> = self
            .call("getUpdates", body, Duration::from_secs(self.poll_timeout + 15))
            .await?;
        Ok(decode_updates(raw))
    }

    /// Fetch pending updates without waiting (used to skip the backlog on first start).
    pub async fn get_updates_now(&self, offset: i64) -> Result<Vec<Update>, Error> {
        let body = json!({ "offset": offset, "timeout": 0, "allowed_updates": ["message", "callback_query"] });
        let raw: Vec<Value> = self.call("getUpdates", body, Duration::from_secs(20)).await?;
        Ok(decode_updates(raw))
    }

    /// Send plain text (no parse mode), split into Telegram-sized messages.
    /// Retries on flood control.
    /// Returns the IDs of the messages sent.
    pub async fn send_text(&self, chat_id: i64, text: &str, reply_to: Option<i64>) -> Result<Vec<i64>, Error> {
        let mut sent = Vec::new();
        for (i, chunk) in split_message(text, MAX_MESSAGE_LEN).iter().enumerate() {
            let body = self.message_body(chat_id, chunk, if i == 0 { reply_to } else { None });
            sent.push(self.send_with_retry(body).await?);
        }
        Ok(sent)
    }

    /// The pieces `send_markdown` sends for `text`: each fits one Telegram message once rendered, with
    /// code fences closed and reopened across pieces. Deterministic, so a reply cut off by a restart can
    /// be resumed at the first piece not yet sent.
    pub fn markdown_chunks(text: &str) -> Vec<String> {
        markdown::balance_fences(split_message(text, MARKDOWN_CHUNK_LEN))
    }

    /// Send Markdown (as a model writes it) rendered as Telegram HTML, split into
    /// Telegram-sized messages. A chunk Telegram refuses to parse, or that grows
    /// past the limit once rendered, is sent as plain text instead.
    /// Returns the IDs of the messages sent.
    pub async fn send_markdown(&self, chat_id: i64, text: &str, reply_to: Option<i64>) -> Result<Vec<i64>, Error> {
        self.send_markdown_with_buttons(chat_id, text, reply_to, &[]).await
    }

    /// Like [`Self::send_markdown`], with an inline keyboard (rows of buttons) on the last message. No rows, no keyboard.
    pub async fn send_markdown_with_buttons(
        &self,
        chat_id: i64,
        text: &str,
        reply_to: Option<i64>,
        rows: &[Vec<Button>],
    ) -> Result<Vec<i64>, Error> {
        let chunks = Self::markdown_chunks(text);
        let mut sent = Vec::new();
        for (i, chunk) in chunks.iter().enumerate() {
            let markup = (i + 1 == chunks.len() && !rows.is_empty()).then(|| keyboard(rows));
            sent.extend(
                self.send_markdown_chunk_with(chat_id, chunk, if i == 0 { reply_to } else { None }, markup)
                    .await?,
            );
        }
        Ok(sent)
    }

    /// Send one piece from [`Self::markdown_chunks`]; returns the IDs of the messages it took.
    pub async fn send_markdown_chunk(
        &self,
        chat_id: i64,
        chunk: &str,
        reply_to: Option<i64>,
    ) -> Result<Vec<i64>, Error> {
        self.send_markdown_chunk_with(chat_id, chunk, reply_to, None).await
    }

    /// One chunk, with `markup` (a keyboard) on the last message it takes.
    async fn send_markdown_chunk_with(
        &self,
        chat_id: i64,
        chunk: &str,
        reply_to: Option<i64>,
        markup: Option<Value>,
    ) -> Result<Vec<i64>, Error> {
        let html = markdown::to_telegram_html(chunk);
        if !html.trim().is_empty() && utf16_len(&html) <= MAX_MESSAGE_LEN {
            let mut body = self.message_body(chat_id, &html, reply_to);
            body["parse_mode"] = json!("HTML");
            if let Some(m) = &markup {
                body["reply_markup"] = m.clone();
            }
            match self.send_with_retry(body).await {
                Ok(id) => return Ok(vec![id]),
                Err(Error::Api {
                    code: 400, description, ..
                }) => {
                    tracing::warn!("Telegram refused the formatted reply ({description}); sending it as plain text");
                }
                Err(e) => return Err(e),
            }
        }
        let mut sent = Vec::new();
        let parts = split_message(chunk, MAX_MESSAGE_LEN);
        for (j, part) in parts.iter().enumerate() {
            let mut body = self.message_body(chat_id, part, if j == 0 { reply_to } else { None });
            if j + 1 == parts.len()
                && let Some(m) = &markup
            {
                body["reply_markup"] = m.clone();
            }
            sent.push(self.send_with_retry(body).await?);
        }
        Ok(sent)
    }

    /// Take the buttons off a message, leaving its text as it is.
    pub async fn clear_keyboard(&self, chat_id: i64, message_id: i64) -> Result<(), Error> {
        let body = json!({ "chat_id": chat_id, "message_id": message_id, "reply_markup": keyboard(&[]) });
        match self
            .call::<Value>("editMessageReplyMarkup", body, Duration::from_secs(20))
            .await
        {
            Ok(_) => Ok(()),
            Err(Error::Api { description, .. }) if description.contains("message is not modified") => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Send one plain-text message with an inline keyboard (rows of buttons); returns its ID.
    pub async fn send_card(
        &self,
        chat_id: i64,
        text: &str,
        rows: &[Vec<Button>],
        reply_to: Option<i64>,
    ) -> Result<i64, Error> {
        let mut body = self.message_body(chat_id, text, reply_to);
        body["reply_markup"] = keyboard(rows);
        self.send_with_retry(body).await
    }

    /// Send one plain message (no Markdown, no keyboard) and return its ID.
    pub async fn send_plain(&self, chat_id: i64, text: &str, reply_to: Option<i64>) -> Result<i64, Error> {
        self.send_with_retry(self.message_body(chat_id, text, reply_to)).await
    }

    /// Delete one of the bot's messages. A message that is already gone is not an error.
    pub async fn delete_message(&self, chat_id: i64, message_id: i64) -> Result<(), Error> {
        let body = json!({ "chat_id": chat_id, "message_id": message_id });
        match self.call::<Value>("deleteMessage", body, Duration::from_secs(10)).await {
            Ok(_) => Ok(()),
            Err(Error::Api { description, .. }) if description.contains("message to delete not found") => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Replace a card's text and keyboard. An empty `rows` removes the buttons.
    pub async fn edit_card(
        &self,
        chat_id: i64,
        message_id: i64,
        text: &str,
        rows: &[Vec<Button>],
    ) -> Result<(), Error> {
        let body = json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "text": text,
            "link_preview_options": { "is_disabled": true },
            "reply_markup": keyboard(rows),
        });
        match self
            .call::<Value>("editMessageText", body, Duration::from_secs(20))
            .await
        {
            Ok(_) => Ok(()),
            // A tap that changes nothing (say, the current page again) is not an error.
            Err(Error::Api { description, .. }) if description.contains("message is not modified") => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Acknowledge a button tap so the client stops its spinner; `text` shows as a brief toast.
    pub async fn answer_callback(&self, id: &str, text: Option<&str>) -> Result<(), Error> {
        let mut body = json!({ "callback_query_id": id });
        if let Some(t) = text {
            body["text"] = json!(t);
        }
        self.call::<Value>("answerCallbackQuery", body, Duration::from_secs(10))
            .await
            .map(|_| ())
    }

    fn message_body(&self, chat_id: i64, text: &str, reply_to: Option<i64>) -> Value {
        let mut body = json!({ "chat_id": chat_id, "text": text, "link_preview_options": { "is_disabled": true } });
        if let Some(id) = reply_to {
            body["reply_parameters"] = json!({ "message_id": id, "allow_sending_without_reply": true });
        }
        body
    }

    /// Send one message and return its ID.
    async fn send_with_retry(&self, body: Value) -> Result<i64, Error> {
        let mut attempts = 0;
        loop {
            attempts += 1;
            match self
                .call::<Value>("sendMessage", body.clone(), Duration::from_secs(30))
                .await
            {
                Ok(m) => return Ok(m.get("message_id").and_then(Value::as_i64).unwrap_or(0)),
                Err(Error::Api {
                    retry_after: Some(s), ..
                }) if attempts < 5 => {
                    tokio::time::sleep(Duration::from_secs(s.min(60))).await;
                }
                Err(Error::Transport(_)) if attempts < 5 => {
                    tokio::time::sleep(Duration::from_secs(2 * attempts)).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Send `bytes` as a document named `name` (a fixed name chosen by the bridge), with a short plain caption.
    /// Returns the message's ID. Flood control and network errors are retried a few times, like messages.
    pub async fn send_document(
        &self,
        chat_id: i64,
        name: &str,
        bytes: &[u8],
        caption: &str,
        reply_to: Option<i64>,
    ) -> Result<i64, Error> {
        let url = format!("{}/bot{}/sendDocument", self.api_base, self.token.expose());
        let mut attempts = 0;
        loop {
            attempts += 1;
            let part = reqwest::multipart::Part::bytes(bytes.to_vec())
                .file_name(name.to_string())
                .mime_str("text/markdown")
                .map_err(transport)?;
            let mut form = reqwest::multipart::Form::new()
                .text("chat_id", chat_id.to_string())
                .text("caption", caption.to_string())
                .part("document", part);
            if let Some(id) = reply_to {
                form = form.text(
                    "reply_parameters",
                    json!({ "message_id": id, "allow_sending_without_reply": true }).to_string(),
                );
            }
            let sent = async {
                let resp = self
                    .http
                    .post(&url)
                    .multipart(form)
                    .timeout(Duration::from_secs(60))
                    .send()
                    .await
                    .map_err(transport)?;
                Self::result::<Value>(resp).await
            }
            .await;
            match sent {
                Ok(m) => return Ok(m.get("message_id").and_then(Value::as_i64).unwrap_or(0)),
                Err(Error::Api {
                    retry_after: Some(s), ..
                }) if attempts < 5 => tokio::time::sleep(Duration::from_secs(s.min(60))).await,
                Err(Error::Transport(_)) if attempts < 5 => tokio::time::sleep(Duration::from_secs(2 * attempts)).await,
                Err(e) => return Err(e),
            }
        }
    }

    /// Download a file by its `file_id` (`getFile`, then the file URL), refusing anything over `max` bytes
    /// without reading it all. Bots can download files up to 20 MB.
    pub async fn download(&self, file_id: &str, max: u64) -> Result<Vec<u8>, DownloadError> {
        let info: FileInfo = self
            .call("getFile", json!({ "file_id": file_id }), Duration::from_secs(20))
            .await?;
        if info.file_size.is_some_and(|n| n > max) {
            return Err(DownloadError::TooLarge(max));
        }
        // Telegram's own relative path, such as `photos/file_3.jpg`. Checked anyway, since it goes into a URL.
        let path = info.file_path.unwrap_or_default();
        let safe = !path.is_empty()
            && !path.starts_with('/')
            && !path.split('/').any(|p| p.is_empty() || p == "." || p == "..")
            && path.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b));
        if !safe {
            return Err(Error::Api {
                code: 0,
                description: "Telegram returned no usable file path".into(),
                retry_after: None,
            }
            .into());
        }
        let url = format!("{}/file/bot{}/{}", self.api_base, self.token.expose(), path);
        let mut resp = self
            .http
            .get(url)
            .timeout(Duration::from_secs(120))
            .send()
            .await
            .map_err(transport)?;
        if !resp.status().is_success() {
            return Err(Error::Api {
                code: i64::from(resp.status().as_u16()),
                description: "file download failed".into(),
                retry_after: None,
            }
            .into());
        }
        if resp.content_length().is_some_and(|n| n > max) {
            return Err(DownloadError::TooLarge(max));
        }
        let mut data = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(transport)? {
            if (data.len() + chunk.len()) as u64 > max {
                return Err(DownloadError::TooLarge(max));
            }
            data.extend_from_slice(&chunk);
        }
        Ok(data)
    }

    pub async fn send_typing(&self, chat_id: i64) {
        let _ = self
            .call::<Value>(
                "sendChatAction",
                json!({ "chat_id": chat_id, "action": "typing" }),
                Duration::from_secs(10),
            )
            .await;
    }
}

/// Split `text` into chunks of at most `limit` UTF-16 code units, preferring
/// paragraph, then line, then word boundaries. Never splits inside a character.
pub fn split_message(text: &str, limit: usize) -> Vec<String> {
    let text = if text.trim().is_empty() { "(empty reply)" } else { text };
    let mut out = Vec::new();
    let mut rest = text;
    while utf16_len(rest) > limit {
        // Largest byte index whose prefix fits.
        let mut units = 0;
        let mut hard = 0;
        for (i, ch) in rest.char_indices() {
            if units + ch.len_utf16() > limit {
                break;
            }
            units += ch.len_utf16();
            hard = i + ch.len_utf8();
        }
        let window = &rest[..hard];
        let cut = ["\n\n", "\n", " "]
            .iter()
            .filter_map(|sep| window.rfind(sep).map(|i| i + sep.len()))
            .find(|&i| i > hard / 2)
            .unwrap_or(hard);
        let (head, tail) = rest.split_at(cut);
        let head = head.trim_end();
        if !head.is_empty() {
            out.push(head.to_string());
        }
        rest = tail.trim_start_matches(['\n', ' ']);
    }
    if !rest.trim().is_empty() {
        out.push(rest.to_string());
    }
    out
}

fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_update_that_cannot_be_decoded_is_skipped_but_its_id_still_moves_the_offset() {
        let raw = vec![
            json!({"update_id": 7, "message": {"message_id": "not a number", "chat": 5}}),
            json!({"update_id": 8, "message": {"message_id": 1, "chat": {"id": 5, "type": "private"}, "text": "hi"}}),
            json!({"no_id": true}),
        ];
        let updates = decode_updates(raw);
        assert_eq!(updates.len(), 2, "the one without any ID is dropped");
        assert_eq!(updates[0].update_id, 7);
        assert!(updates[0].message.is_none());
        assert_eq!(updates[1].message.as_ref().unwrap().text.as_deref(), Some("hi"));
    }

    #[test]
    fn short_text_is_one_chunk() {
        assert_eq!(split_message("hello", 4096), vec!["hello"]);
        assert_eq!(split_message("  ", 4096), vec!["(empty reply)"]);
    }

    #[test]
    fn splits_on_paragraphs_and_respects_limit() {
        let para = "word ".repeat(300); // 1500 chars
        let text = format!("{para}\n\n{para}\n\n{para}\n\n{para}");
        let chunks = split_message(&text, 4096);
        assert!(chunks.len() >= 2);
        assert!(chunks.iter().all(|c| utf16_len(c) <= 4096));
        let joined: String = chunks.join(" ").split_whitespace().collect::<Vec<_>>().join(" ");
        let original: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert_eq!(joined, original, "no words lost");
    }

    #[test]
    fn hard_splits_long_words_without_breaking_chars() {
        let text = "é".repeat(5000) + &"😀".repeat(3000);
        let chunks = split_message(&text, 4096);
        assert!(chunks.iter().all(|c| utf16_len(c) <= 4096));
        assert_eq!(chunks.concat(), text);
    }

    #[test]
    fn update_parsing() {
        let raw = r#"[{"update_id":5,"message":{"message_id":9,"from":{"id":42,"is_bot":false,"first_name":"T"},"chat":{"id":42,"type":"private"},"date":1,"text":"hi"}},{"update_id":6,"edited_message":{}}]"#;
        let updates: Vec<Update> = serde_json::from_str(raw).unwrap();
        assert_eq!(updates.len(), 2);
        let m = updates[0].message.as_ref().unwrap();
        assert_eq!(m.chat.kind, "private");
        assert_eq!(m.from.as_ref().unwrap().id, 42);
        assert!(updates[1].message.is_none());
    }
}
