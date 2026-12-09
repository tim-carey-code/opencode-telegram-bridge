//! `/issue <n>`: start a new session seeded with a GitHub issue of the current project. Owner only (checked in
//! `dispatch`). The session is an ordinary plan session, so the issue text can't make it write anything.

use anyhow::Result;

use super::Bridge;
use crate::bridge::Who;
use crate::github;
use crate::store::State;

/// Marks a session whose first prompt carries a GitHub issue's text.
pub(super) fn issue_key(session: &str) -> String {
    format!("issue_session:{session}")
}

/// The issue number a session was spawned from (the marker above only says there is one).
pub(super) fn issue_number_key(session: &str) -> String {
    format!("issue_number:{session}")
}

impl Bridge {
    /// Returns a message to send, or `None` when the session was started and acknowledged.
    pub(super) async fn issue_cmd(
        &self,
        who: &Who,
        update_id: i64,
        chat: i64,
        message_id: i64,
        arg: &str,
    ) -> Result<Option<String>> {
        let Some(number) = arg
            .trim()
            .trim_start_matches('#')
            .parse::<i64>()
            .ok()
            .filter(|n| *n > 0)
        else {
            return Ok(Some("Usage: /spawn #12 (a GitHub issue number)".into()));
        };
        let dir = self.current_dir(who)?;
        let issue = match github::issue(std::path::Path::new(&dir), number).await {
            Ok(i) => i,
            Err(e) => return Ok(Some(format!("Can't read issue #{number}: {e}"))),
        };
        // Derived from the update, so a redelivered update reuses the session.
        let session = format!("ses_telegram_spawn_{update_id}");
        self.create_plan_session_with_id(who, &dir, &session).await?;
        // Remembered, so the build confirmation can say this session holds text written by others.
        self.store.set(&issue_key(&session), "1")?;
        self.store.set(&issue_number_key(&session), &number.to_string())?;
        let q = self.store.enqueue(
            update_id,
            chat,
            message_id,
            &github::issue_prompt(&issue),
            &session,
            who.id,
        )?;
        if !q.duplicate || matches!(q.prompt.state, State::Queued | State::Active) {
            let title: String = issue.title.chars().take(80).collect();
            let sent = self
                .reply(
                    chat,
                    Some(message_id),
                    &format!("Started a session on issue #{number}: {title}\nReply to its answer to follow up there."),
                )
                .await;
            self.store.record_replies(chat, &sent, &session, who.id)?;
        }
        self.wake.notify_one();
        Ok(None)
    }
}
