//! `/issue <n>`: start a new session seeded with a GitHub issue of the current project. Owner only (checked in
//! `dispatch`). The session is an ordinary plan session, so the issue text can't make it write anything, unless the
//! whole text provably comes from an author the owner listed in `opencode.build_issues_from`
//! (`github::issue_with_provenance`): then it starts in build.

use anyhow::Result;

use super::{Bridge, NewPrompt, spawn_session_id};
use crate::bridge::Who;
use crate::github;
use crate::store::{self, State};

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
        let path = std::path::Path::new(&dir);
        let trusted = &self.cfg.opencode.build_issues_from;
        // Build only for the owner, and only when the whole text provably comes from an author the owner listed.
        let fetched = if who.is_owner() && !trusted.is_empty() {
            github::issue_with_provenance(self.gh(), path, number, trusted).await
        } else {
            github::issue_with(self.gh(), path, number)
                .await
                .map(|i| (i, github::Provenance::Untrusted(String::new())))
        };
        let (issue, provenance) = match fetched {
            Ok(x) => x,
            Err(e) => return Ok(Some(format!("Can't read issue #{number}: {e}"))),
        };
        let build = provenance == github::Provenance::Trusted;
        // Derived from the update, so a redelivered update reuses the session.
        let session = spawn_session_id(update_id);
        // Issue text is written by others, so the session starts in plan unless the check above proved otherwise.
        if build {
            self.create_session_inner(who, &dir, &session, true).await?;
        } else {
            self.create_plan_session_with_id(who, &dir, &session).await?;
        }
        // The new session becomes the current one, like /new; the previous one stays in /sessions.
        self.store.set(&who.key(store::KEY_SESSION), &session)?;
        self.store.set(&who.key(&store::session_key(&dir)), &session)?;
        // Remembered, so the build confirmation can say this session holds text written by others.
        self.store.set(&issue_key(&session), "1")?;
        self.store.set(&issue_number_key(&session), &number.to_string())?;
        let q = self.queue_prompt(NewPrompt::text(
            update_id,
            chat,
            message_id,
            &github::issue_prompt_for(&issue, build),
            &session,
            who.id,
        ))?;
        if !q.duplicate || matches!(q.prompt.state, State::Queued | State::Active) {
            let title: String = issue.title.chars().take(80).collect();
            let mode = match &provenance {
                github::Provenance::Trusted => {
                    // Show the start of the text that is about to run with edit and shell rights.
                    let start: String = issue.body.chars().take(300).collect();
                    let more = if issue.body.chars().count() > 300 { "…" } else { "" };
                    format!(
                        "build mode: it will make the changes; /stop stops it. The issue starts:\n{}{more}",
                        start.trim()
                    )
                }
                github::Provenance::Untrusted(why) if !why.is_empty() => {
                    format!("plan mode, because {why}: it will propose an approach")
                }
                github::Provenance::Untrusted(_) => "plan mode: it will propose an approach".into(),
            };
            let sent = self
                .reply(
                    chat,
                    Some(message_id),
                    &format!(
                        "Started a session on issue #{number}: {title}\nIt is now your current session ({mode}); /sessions takes you back to the previous one."
                    ),
                )
                .await;
            self.store.record_replies(chat, &sent, &session, who.id)?;
        }
        self.wake.notify_one();
        Ok(None)
    }
}
