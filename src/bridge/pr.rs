//! Offering a pull request after a build turn (owner only), and reporting CI back to the chat.
//!
//! After a build-mode turn ends, if the project folder has uncommitted changes, the owner gets a card that lists
//! them. Only a tap on "Push and open a PR" does anything: it commits everything to a new branch, pushes it and
//! opens a pull request through the logged-in `gh` (see `src/github.rs`), then puts the project back on its own
//! branch. The bot then watches the PR's checks for a while and says how they ended.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use tracing::{info, warn};

use std::sync::Arc;

use super::cards::Card;
use super::{Bridge, Who};
use crate::github;
use crate::telegram::Button;

/// Files listed on the card before "and N more".
const LIST_MAX: usize = 15;
/// How long, and how often, CI is checked after a PR is opened.
const CI_WATCH: Duration = Duration::from_secs(30 * 60);
const CI_EVERY: Duration = Duration::from_secs(45);

impl Bridge {
    /// The project folder of `session` if it is one of the owner's configured projects.
    async fn pr_dir(&self, session: &str) -> Option<PathBuf> {
        let dir = self.oc.get_session(session).await.ok()?.location?.directory;
        let o = &self.cfg.opencode;
        let known = std::iter::once(&o.project_dir).chain(o.projects.iter().map(|(_, d)| d));
        known
            .into_iter()
            .any(|d| d.as_path() == Path::new(&dir))
            .then(|| PathBuf::from(dir))
    }

    /// After a finished build turn: offer to open a PR if there is something to commit. Never fails the turn.
    pub(super) async fn offer_pr(&self, who: &Who, chat: i64, session: &str, prompt_text: &str) {
        if !who.is_owner() {
            return;
        }
        let Some(dir) = self.pr_dir(session).await else { return };
        let files = match github::changed_files(&dir).await {
            Ok(f) if !f.is_empty() => f,
            _ => return,
        };
        let mut lines: Vec<String> = files.iter().take(LIST_MAX).cloned().collect();
        if files.len() > LIST_MAX {
            lines.push(format!("… and {} more", files.len() - LIST_MAX));
        }
        let title: String = prompt_text.lines().next().unwrap_or("").chars().take(70).collect();
        let title = if title.trim().is_empty() {
            "Changes from Telegram".to_string()
        } else {
            title
        };
        let text = format!(
            "The project has uncommitted changes:\n{}\n\nPush them on a new branch and open a pull request? \
             Everything listed is committed, nothing else is touched.",
            lines.join("\n")
        );
        let rows: Vec<Vec<Button>> = vec![vec![
            ("✅ Push and open a PR".into(), "c:p:0".into()),
            ("No thanks".into(), "c:p:1".into()),
        ]];
        self.send_card(
            who,
            chat,
            None,
            &text,
            &rows,
            &Card::OpenPr {
                session: session.to_string(),
                title,
            },
        )
        .await;
    }

    /// The tap on the card.
    pub(super) async fn open_pr_tap(
        self: &Arc<Self>,
        who: &Who,
        chat: i64,
        session: &str,
        title: &str,
        yes: bool,
    ) -> Result<String> {
        if !yes {
            return Ok("Okay, nothing was pushed.".into());
        }
        if !who.is_owner() {
            return Ok("Only the bot's owner can open pull requests.".into());
        }
        let Some(dir) = self.pr_dir(session).await else {
            return Ok("That session's project is no longer one of yours.".into());
        };
        let branch = format!("telegram/{}", crate::store::now_ms());
        let body = "Opened from Telegram by opencode-telegram after a build session.";
        let url = match github::open_pr(&dir, &branch, title, body).await {
            Ok(u) => u,
            Err(e) => {
                warn!("opening a PR failed: {e:#}");
                return Ok(format!("Could not open the pull request: {e}"));
            }
        };
        info!("pull request opened from Telegram");
        let bridge = Arc::clone(self);
        let watched = url.clone();
        tokio::spawn(async move { bridge.watch_ci(chat, dir, watched).await });
        Ok(format!(
            "Opened {url}\nThe project is back on its own branch. I'll report CI here."
        ))
    }

    /// Poll the PR's checks until none is pending or the time is up, then say how they ended.
    async fn watch_ci(&self, chat: i64, dir: PathBuf, url: String) {
        let started = std::time::Instant::now();
        let mut last = String::new();
        while started.elapsed() < CI_WATCH {
            tokio::time::sleep(CI_EVERY).await;
            let Ok(checks) = github::checks(&dir, &url).await else {
                continue;
            };
            if checks.is_empty() && started.elapsed() < Duration::from_secs(120) {
                continue; // checks may not have been created yet
            }
            let (text, pending) = github::summarize(&checks);
            if !pending {
                self.reply_only(chat, None, &format!("{text}\n{url}")).await;
                return;
            }
            last = text;
        }
        self.reply_only(
            chat,
            None,
            &format!("{last} (stopped watching after 30 minutes)\n{url}"),
        )
        .await;
    }
}
