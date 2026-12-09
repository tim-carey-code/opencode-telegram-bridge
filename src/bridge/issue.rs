//! `/issue <n>`: start a new session seeded with a GitHub issue of the current project. Owner only (checked in
//! `dispatch`). The session is an ordinary plan session, so the issue text can't make it write anything.

use anyhow::Result;

use super::Bridge;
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

/// The rule behind [`Bridge::issue_starts_in_build`]: the owner, and an issue author on the owner's list.
fn issue_build(owner: bool, trusted: &[String], issue: &github::Issue) -> bool {
    owner
        && issue
            .author
            .as_ref()
            .is_some_and(|a| trusted.contains(&a.login.to_lowercase()))
}

impl Bridge {
    /// Whether an issue session starts in build: only the owner's, only for an author the owner listed.
    pub(super) fn issue_starts_in_build(&self, who: &Who, issue: &github::Issue) -> bool {
        issue_build(who.is_owner(), &self.cfg.opencode.build_issues_from, issue)
    }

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
        // Issue text is written by others, so the session starts in plan unless the owner has listed the issue's
        // author in `opencode.build_issues_from`. Admins' issue sessions always start in plan.
        let build = self.issue_starts_in_build(who, &issue);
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
        let q = self.store.enqueue(
            update_id,
            chat,
            message_id,
            &github::issue_prompt_for(&issue, build),
            &session,
            who.id,
        )?;
        if !q.duplicate || matches!(q.prompt.state, State::Queued | State::Active) {
            let title: String = issue.title.chars().take(80).collect();
            let sent = self
                .reply(
                    chat,
                    Some(message_id),
                    &format!(
                        "Started a session on issue #{number}: {title}\nIt is now your current session ({}); /sessions takes you back to the previous one.",
                        if build { "build mode: it will make the changes" } else { "plan mode: it will propose an approach" }
                    ),
                )
                .await;
            self.store.record_replies(chat, &sent, &session, who.id)?;
        }
        self.wake.notify_one();
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn issue(author: Option<&str>) -> github::Issue {
        github::Issue {
            number: 1,
            title: "t".into(),
            body: String::new(),
            url: "u".into(),
            author: author.map(|l| github::Author { login: l.into() }),
        }
    }

    #[test]
    fn only_the_owners_issues_from_listed_authors_start_in_build() {
        let trusted = vec!["tim".to_string()];
        assert!(
            issue_build(true, &trusted, &issue(Some("Tim"))),
            "logins match without case"
        );
        assert!(!issue_build(false, &trusted, &issue(Some("tim"))), "never for an admin");
        assert!(!issue_build(true, &trusted, &issue(Some("stranger"))));
        assert!(!issue_build(true, &trusted, &issue(None)), "no author known: plan");
        assert!(!issue_build(true, &[], &issue(Some("tim"))), "off by default");
    }
}
