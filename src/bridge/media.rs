//! Photos and files sent in Telegram, passed to the session with the prompt.
//!
//! A photo or file message is first kept in SQLite as a reference (`media_parts`), before its update is
//! acknowledged to Telegram. Album parts arrive as separate updates with a shared `media_group_id`, usually
//! with the caption on only one of them, so a group is built a moment after its newest part. Building one
//! downloads each file, checks its type and size from the bytes (`crate::attachments`), and stores the files
//! with the prompt in one transaction, then acknowledges. The worker sends them inline as `data:` URLs.
//! Nothing is written to disk outside the database, so no session can read or run them, and a refused
//! group is answered with the reason for each file.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::{debug, info, warn};

use super::{Bridge, Command, parse_command, registry, short_error};
use crate::attachments::{self, ACCEPTED, Attachment, MAX_FILE_BYTES, MAX_FILES, MAX_TOTAL_BYTES};
use crate::store::{self, MediaPart, Prompt};
use crate::telegram::{self, DownloadError};

/// How long an album waits after its newest part for the rest.
pub(crate) const ALBUM_WAIT: Duration = Duration::from_millis(1500);
/// How long files are kept after their prompt ends (for `/retry`).
const KEEP_FILES: Duration = Duration::from_secs(7 * 24 * 3600);

/// The Telegram file a media part refers to.
#[derive(Debug, Serialize, Deserialize)]
struct FileRef {
    file_id: String,
    /// The sender's file name (documents only); a label, never a path.
    name: Option<String>,
    /// As Telegram reports it, to refuse an oversized file before downloading it.
    size: Option<u64>,
    /// Set for an album part that can't be used (a video, or a caption with another command). It is kept, so
    /// the whole album is refused rather than built without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refused: Option<String>,
}

/// How long album parts that no part mentioned the bot are kept, in case a part that does arrives late.
const UNMEANT_WAIT: Duration = Duration::from_secs(60);
const COMMAND_WITH_FILES: &str = "Files go with a plain caption or /ask; other commands don't take files";

/// Whether a message carries media, supported or not, so it goes through [`Bridge::take_media`].
pub(super) fn is_media(msg: &telegram::Message) -> bool {
    msg.has_attachment() || msg.media_group_id.is_some() || msg.unsupported.kind().is_some()
}

/// The answer to a private message the bridge can't use.
pub(super) fn refusal(msg: &telegram::Message) -> String {
    match msg.unsupported.kind() {
        Some(kind) => format!("I can't take {kind}. I accept text, and {ACCEPTED}."),
        None => format!("I accept text, and {ACCEPTED}."),
    }
}

/// The best photo size to fetch: the largest Telegram says fits the limit.
fn pick_photo(sizes: &[telegram::PhotoSize]) -> Option<&telegram::PhotoSize> {
    sizes
        .iter()
        .filter(|p| p.file_size.is_none_or(|n| n <= MAX_FILE_BYTES))
        .max_by_key(|p| p.width * p.height)
        .or_else(|| sizes.iter().min_by_key(|p| p.width * p.height))
}

/// The sender may use the bot in this chat: the same rule as `intake`, without the "meant for the bot" part.
/// Used for album parts that `intake` ignored because only another part carries the @mention.
fn allowed_here(msg: &telegram::Message, cfg: &crate::config::TelegramConfig) -> bool {
    let Some(from) = &msg.from else { return false };
    let person = !from.is_bot && (from.id == cfg.allowed_user_id || cfg.guests.iter().any(|g| g.id == from.id));
    let chat = match msg.chat.kind.as_str() {
        "private" => msg.chat.id == from.id,
        "group" | "supergroup" => cfg.allowed_chat_ids.contains(&msg.chat.id),
        _ => false,
    };
    person && chat
}

impl Bridge {
    /// Keep a photo or file message until its prompt is built. `text` is the accepted caption, or `None` for
    /// an album part in a group that wasn't itself meant for the bot.
    pub(super) async fn take_media(&self, update_id: i64, msg: &telegram::Message, text: Option<String>) -> Result<()> {
        if !allowed_here(msg, &self.cfg.telegram) {
            return Ok(());
        }
        let Some(who) = msg.from.as_ref().and_then(|u| self.who(u.id)) else {
            return Ok(());
        };
        let chat = msg.chat.id;
        let mid = Some(msg.message_id);
        let album = msg.media_group_id.is_some();
        // A part that can't be used: answered at once on its own, kept as a refusal inside an album.
        let mut refused = match msg.unsupported.kind() {
            Some(kind) => Some(format!("I can't take {kind}")),
            None if !msg.has_attachment() => Some(format!("I accept text, and {ACCEPTED}")),
            None => None,
        };
        let text = match text.as_deref() {
            None => None,
            // A plain caption, or one that starts a command a file may caption (`/ask`, `/code`: the command table).
            Some(t) => match parse_command(t) {
                Command::Prompt(p) => Some(p.to_string()),
                Command::Ask(p) if registry::takes_files(t) => Some(p.to_string()),
                _ => {
                    refused.get_or_insert_with(|| COMMAND_WITH_FILES.to_string());
                    Some(String::new())
                }
            },
        };
        if !album && let Some(why) = &refused {
            if text.is_some() {
                self.reply_only(chat, mid, &format!("{why}. Nothing was queued.")).await;
            }
            return Ok(());
        }
        let file = if let Some(why) = refused {
            FileRef {
                file_id: String::new(),
                name: None,
                size: None,
                refused: Some(why),
            }
        } else if let Some(doc) = &msg.document {
            FileRef {
                file_id: doc.file_id.clone(),
                name: doc.file_name.clone(),
                size: doc.file_size,
                refused: None,
            }
        } else {
            let Some(p) = msg.photo.as_deref().and_then(pick_photo) else {
                return Ok(());
            };
            FileRef {
                file_id: p.file_id.clone(),
                name: None,
                size: p.file_size,
                refused: None,
            }
        };
        let (group_key, wait) = match &msg.media_group_id {
            // Album IDs are only unique per sender, so the key names the chat and the person too.
            Some(g) => (format!("album:{chat}:{}:{g}", who.id), ALBUM_WAIT),
            None => (format!("update:{update_id}"), Duration::ZERO),
        };
        self.store.stash_media(&MediaPart {
            update_id,
            group_key,
            chat_id: chat,
            user_id: who.id,
            tg_message_id: msg.message_id,
            reply_to: msg.reply_to_message.as_ref().map(|r| r.message_id),
            text,
            file: serde_json::to_string(&file)?,
            ready_at: store::now_ms() + wait.as_millis() as i64,
        })?;
        Ok(())
    }

    /// Build prompts from stored media forever, and delete old files now and then.
    pub async fn media_loop(self: &Arc<Self>) -> Result<()> {
        let mut last_prune = None::<std::time::Instant>;
        loop {
            if last_prune.is_none_or(|t| t.elapsed() > Duration::from_secs(3600)) {
                let cutoff = store::now_ms() - KEEP_FILES.as_millis() as i64;
                if let Err(e) = self.store.prune_files(cutoff) {
                    warn!("deleting old files failed: {e:#}");
                }
                last_prune = Some(std::time::Instant::now());
            }
            if let Err(e) = self.flush_media(false).await {
                warn!("building prompts from files failed, retrying: {e:#}");
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// Build every group whose wait is over (every group with `all`). A storage error leaves the group for
    /// the next round.
    pub(crate) async fn flush_media(&self, all: bool) -> Result<()> {
        for group in self.store.ready_media(store::now_ms(), all)? {
            self.build_media(group).await?;
        }
        Ok(())
    }

    async fn build_media(&self, parts: Vec<MediaPart>) -> Result<()> {
        let key = parts[0].group_key.clone();
        // Only these parts are marked done, so a part that arrives while the group is built gets its own turn.
        let ids: Vec<i64> = parts.iter().map(|p| p.update_id).collect();
        // A late part of an album already built for the bot belongs to the bot too.
        let meant_before = parts.iter().all(|p| p.text.is_none()) && self.store.media_group_was_meant(&key)?;
        let first = match parts.iter().find(|p| p.text.is_some()) {
            Some(f) => f,
            None if meant_before => &parts[0],
            None => {
                // Not meant for the bot (yet): a part with the mention may still come.
                let newest = parts.iter().map(|p| p.ready_at).max().unwrap_or(0);
                if store::now_ms() - newest >= UNMEANT_WAIT.as_millis() as i64 {
                    debug!("ignored an album not meant for the bot");
                    self.store.finish_media(&ids)?;
                }
                return Ok(());
            }
        };
        let (chat, mid) = (first.chat_id, Some(first.tg_message_id));
        let Some(who) = self.who(first.user_id) else {
            return self.store.finish_media(&ids);
        };
        let caption = parts
            .iter()
            .filter_map(|p| p.text.as_deref())
            .filter(|t| !t.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        let reply_to = parts
            .iter()
            .filter(|p| p.text.is_some() || meant_before)
            .find_map(|p| p.reply_to);

        let files = match self.fetch_files(&parts).await {
            Ok(f) => f,
            Err(why) => {
                info!(user = who.id, "refused files: {why}");
                self.store.finish_media(&ids)?;
                self.reply_only(chat, mid, &format!("Nothing was queued. {why}")).await;
                return Ok(());
            }
        };
        let queued = async {
            self.ensure_guest_session(&who).await?;
            let (session, current) = self.prompt_session(&who, chat, reply_to).await?;
            let text = match (caption.is_empty(), files.len()) {
                (false, _) => caption.clone(),
                (true, 1) => attachments::NO_CAPTION.to_string(),
                (true, _) => attachments::NO_CAPTION_MANY.to_string(),
            };
            // Persist first (files, prompt and the parts' end together), then acknowledge.
            let q = self.store.enqueue_with_files(
                parts[0].update_id,
                chat,
                first.tg_message_id,
                &text,
                &session,
                who.id,
                &files,
                &ids,
            )?;
            let what = match files.len() {
                1 => " with 1 file".to_string(),
                n => format!(" with {n} files"),
            };
            self.ack_queued(&who, chat, mid, &q, &session, &current, &what).await?;
            anyhow::Ok(())
        }
        .await;
        match queued {
            Ok(()) => self.wake.notify_one(),
            Err(e) if e.chain().any(|c| c.is::<rusqlite::Error>()) => return Err(e),
            Err(e) => {
                warn!(user = who.id, "queuing files failed: {e:#}");
                self.store.finish_media(&ids)?;
                self.reply_only(chat, mid, &short_error(&e)).await;
            }
        }
        Ok(())
    }

    /// Download and check every file of a group. On any refusal, the reasons for all refused files.
    /// Nothing is downloaded when a part is refused up front, and downloads stop at the first refusal.
    async fn fetch_files(&self, parts: &[MediaPart]) -> Result<Vec<Attachment>, String> {
        let limits = format!(
            "I accept {ACCEPTED}: up to {MAX_FILES} per message, {} per image or PDF, {} per text file, {} together.",
            attachments::human(MAX_FILE_BYTES),
            attachments::human(attachments::MAX_TEXT_BYTES),
            attachments::human(MAX_TOTAL_BYTES),
        );
        if parts.len() > MAX_FILES {
            return Err(format!("At most {MAX_FILES} files go with one prompt.\n\n{limits}"));
        }
        let mut refs = Vec::new();
        let mut refused = Vec::new();
        for (i, part) in parts.iter().enumerate() {
            let Ok(file) = serde_json::from_str::<FileRef>(&part.file) else {
                refused.push(format!("Part {}: unreadable reference.", i + 1));
                continue;
            };
            let label = file.name.clone().map_or_else(
                || format!("Part {}", i + 1),
                |n| attachments::display_name(Some(&n), "", i),
            );
            if let Some(why) = &file.refused {
                refused.push(format!("{label}: {why}."));
            } else if file.size.is_some_and(|n| n > MAX_FILE_BYTES) {
                refused.push(format!(
                    "{label}: it is larger than {}.",
                    attachments::human(MAX_FILE_BYTES)
                ));
            }
            refs.push((label, file));
        }
        if !refused.is_empty() {
            return Err(format!("{}\n\n{limits}", refused.join("\n")));
        }
        if refs.iter().filter_map(|(_, f)| f.size).sum::<u64>() > MAX_TOTAL_BYTES {
            return Err(format!(
                "Together the files are larger than {}.\n\n{limits}",
                attachments::human(MAX_TOTAL_BYTES)
            ));
        }
        let mut files = Vec::new();
        let mut total = 0u64;
        for (i, (label, file)) in refs.iter().enumerate() {
            // Never fetch more than what is left of the message's budget.
            let budget = MAX_FILE_BYTES.min(MAX_TOTAL_BYTES - total);
            let why = match self.download(file, budget).await {
                Err(why) if budget < MAX_FILE_BYTES && why.starts_with("it is larger") => format!(
                    "together with the files before it, it is larger than {}",
                    attachments::human(MAX_TOTAL_BYTES)
                ),
                Err(why) => why,
                Ok(data) => match attachments::classify(&data) {
                    Err(why) => why,
                    Ok(mime) => {
                        total += data.len() as u64;
                        files.push(Attachment {
                            name: attachments::display_name(file.name.as_deref(), mime, i),
                            mime,
                            data,
                        });
                        continue;
                    }
                },
            };
            return Err(format!("{label}: {why}.\n\n{limits}"));
        }
        Ok(files)
    }

    /// One file from Telegram, retrying a broken connection a few times.
    async fn download(&self, file: &FileRef, max: u64) -> Result<Vec<u8>, String> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            match self.tg.download(&file.file_id, max).await {
                Ok(data) => return Ok(data),
                Err(DownloadError::TooLarge(n)) => return Err(format!("it is larger than {}", attachments::human(n))),
                Err(DownloadError::Telegram(telegram::Error::Transport(e))) if attempt < 4 => {
                    warn!("downloading a file failed, retrying: {e}");
                    tokio::time::sleep(Duration::from_secs(2 * attempt)).await;
                }
                Err(e) => {
                    warn!("downloading a file failed: {e}");
                    return Err("Telegram didn't hand it over; please send it again".into());
                }
            }
        }
    }

    /// The `files` of a prompt, for OpenCode.
    pub(super) fn prompt_files(&self, p: &Prompt) -> Result<Vec<Value>> {
        match self.store.attachments(p.id)? {
            Some(files) => Ok(files.iter().map(Attachment::to_prompt_file).collect()),
            None => bail!("its files were deleted"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size(w: i64, bytes: Option<u64>) -> telegram::PhotoSize {
        telegram::PhotoSize {
            file_id: format!("f{w}"),
            width: w,
            height: w,
            file_size: bytes,
        }
    }

    #[test]
    fn the_largest_photo_that_fits_is_fetched() {
        let sizes = [
            size(90, Some(1_000)),
            size(800, Some(90_000)),
            size(4000, Some(30_000_000)),
        ];
        assert_eq!(pick_photo(&sizes).unwrap().file_id, "f800");
        assert_eq!(pick_photo(&[size(90, None)]).unwrap().file_id, "f90");
        assert!(pick_photo(&[]).is_none());
    }
}
