//! `/undo`: put back the files the current session's last turn changed, and drop that turn from the session's
//! history, using OpenCode's own snapshot and revert support. Needs a confirmation tap that lists the files; only
//! the person's own current session is ever touched, and never while a turn is running.

use anyhow::Result;

use super::cards::Card;
use super::{Bridge, Who};
use crate::telegram::Button;

/// Files shown on the card before "and N more".
const LIST_MAX: usize = 15;

impl Bridge {
    pub(super) async fn undo_card(&self, who: &Who, chat: i64, reply_to: Option<i64>) -> Result<()> {
        let session = self.current_session(who)?;
        if self.session_busy(&session).await {
            self.reply_only(
                chat,
                reply_to,
                "A turn is running in this session. /stop it first, then /undo.",
            )
            .await;
            return Ok(());
        }
        let Some(last) = self.store.last_finished_in(&session)? else {
            self.reply_only(chat, reply_to, "Nothing to undo in this session yet.")
                .await;
            return Ok(());
        };
        let files = match self.oc.last_turn_files(&session).await {
            Ok(f) => f,
            Err(e) => {
                self.reply_only(chat, reply_to, &format!("Can't read the last turn's changes: {e}"))
                    .await;
                return Ok(());
            }
        };
        if files.is_empty() {
            self.reply_only(
                chat,
                reply_to,
                "The last turn changed no files, so there is nothing to undo.",
            )
            .await;
            return Ok(());
        }
        let dir = self.current_dir(who)?;
        let mut lines: Vec<String> = files
            .iter()
            .take(LIST_MAX)
            .map(|f| {
                format!(
                    "{} {} (+{} −{})",
                    f.status,
                    crate::dashboard::scrub(&f.file, &dir),
                    f.additions,
                    f.deletions
                )
            })
            .collect();
        if files.len() > LIST_MAX {
            lines.push(format!("… and {} more", files.len() - LIST_MAX));
        }
        let label = self.session_label(&session).await;
        let text = format!(
            "Undo the last turn of {label}?\n{}\n\nThese files go back to how they were before that turn, and the turn \
             (your prompt and the answer) is removed from the session's history. This can't be undone.",
            lines.join("\n")
        );
        let rows: Vec<Vec<Button>> = vec![vec![
            ("↩️ Yes, undo it".into(), "c:u:0".into()),
            ("Cancel".into(), "c:u:1".into()),
        ]];
        self.send_card(
            who,
            chat,
            reply_to,
            &text,
            &rows,
            &Card::Undo {
                session,
                message_id: last.oc_message_id,
            },
        )
        .await;
        Ok(())
    }

    /// The tap on the card.
    pub(super) async fn undo_tap(&self, who: &Who, session: &str, message_id: &str, yes: bool) -> Result<String> {
        if !yes {
            return Ok("Cancelled. Nothing was changed.".into());
        }
        if self.current_session(who).ok().as_deref() != Some(session) {
            return Ok("That card is out of date: you moved to another session. Send /undo again.".into());
        }
        // Shared with the queue worker, so no prompt starts mid-revert.
        let lock = self.session_lock(session);
        let _guard = lock.lock().await;
        if self.session_busy(session).await {
            return Ok("A turn is running in this session. /stop it first, then /undo.".into());
        }
        // Only the turn the card showed: if another one ran since, the card is stale.
        match self.store.last_finished_in(session)? {
            Some(p) if p.oc_message_id == message_id => {}
            _ => return Ok("The session has moved on since that card. Send /undo again.".into()),
        }
        if let Err(e) = self.oc.revert_stage(session, message_id).await {
            return Ok(format!("OpenCode could not put the files back: {e}"));
        }
        if let Err(e) = self.oc.revert_commit(session).await {
            return Ok(format!(
                "The files were put back, but OpenCode could not drop the turn from the history: {e}"
            ));
        }
        Ok("Undone: the files are back as they were, and that turn is gone from the session.".into())
    }

    /// A turn is queued for, active in, or running in `session`.
    async fn session_busy(&self, session: &str) -> bool {
        let queued = self
            .store
            .pending()
            .map(|p| p.iter().any(|p| p.session_id.as_deref() == Some(session)))
            .unwrap_or(true);
        queued || self.oc.is_running(session).await.unwrap_or(true)
    }
}
