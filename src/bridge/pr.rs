//! Offering a pull request after a build turn (owner only), and reporting CI back to the chat.
//!
//! After a build-mode turn ends, if the project folder has changes, the owner gets a card listing every file that
//! would go in, and the files left out because they look secret. Only a tap on "Push and open a PR" does anything,
//! and only if the folder still holds exactly what the card showed (same files, same contents) and no turn is queued
//! or running anywhere. It then builds a commit of exactly the listed files in a temporary index, pushes it as a new
//! `telegram/<time>` branch and opens the pull request with the logged-in `gh` (see `src/github.rs`). The working tree
//! and the checked-out branch are never touched. The bot then watches the PR's checks for a while.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use tracing::{info, warn};

use super::cards::Card;
use super::{Bridge, Who};
use crate::github::{self, Entry, MAX_FILES};
use crate::telegram::Button;

/// How long, and how often, CI is checked after a PR is opened.
const CI_WATCH: Duration = Duration::from_secs(30 * 60);
const CI_EVERY: Duration = Duration::from_secs(45);

fn status_word(s: &str) -> &'static str {
    match s {
        "A" => "added",
        "D" => "deleted",
        _ => "modified",
    }
}

impl Bridge {
    /// The project folder of `session` if it is one of the owner's configured projects.
    pub(super) async fn pr_dir(&self, session: &str) -> Option<PathBuf> {
        let dir = self.oc.get_session(session).await.ok()?.location?.directory;
        let o = &self.cfg.opencode;
        let known = std::iter::once(&o.project_dir).chain(o.projects.iter().map(|(_, d)| d));
        known
            .into_iter()
            .any(|d| d.as_path() == Path::new(&dir))
            .then(|| PathBuf::from(dir))
    }

    /// The lock for PR operations on one folder.
    pub(super) fn dir_lock(&self, dir: &Path) -> Arc<tokio::sync::Mutex<()>> {
        self.session_lock(&format!("dir:{}", dir.display()))
    }

    /// Whether another person works in `dir` (an admin's project), so the changes may not all be the owner's.
    fn shared_folder(&self, dir: &Path) -> Vec<String> {
        self.cfg
            .telegram
            .guests
            .iter()
            .filter(|g| g.project.1.as_path() == dir)
            .map(|g| g.name.clone())
            .collect()
    }

    /// After a finished build turn: offer to open a PR if there is something to commit. Never fails the turn.
    pub(super) async fn offer_pr(&self, who: &Who, chat: i64, session: &str, prompt_text: &str) {
        if !who.is_owner() {
            return;
        }
        let Some(dir) = self.pr_dir(session).await else { return };
        let changes = match github::changes(&dir).await {
            Ok(c) if !c.files.is_empty() || !c.left_out.is_empty() => c,
            _ => return,
        };
        match github::unpushed_commits(&dir).await {
            Ok(0) => {}
            Ok(n) => {
                self.reply_only(
                    chat,
                    None,
                    &format!("Not offering a pull request: the project has {n} local commit(s) that are not pushed, and they would be included. Push or drop them first."),
                )
                .await;
                return;
            }
            Err(_) => return,
        }
        let mut text = String::new();
        if changes.files.is_empty() {
            text.push_str(
                "The project has changes, but all of them look secret, so there is nothing I would commit.\n",
            );
        } else if changes.files.len() > MAX_FILES {
            text.push_str(&format!(
                "The project has {} changed files, too many to review here. Commit them from a terminal.\n",
                changes.files.len()
            ));
        } else {
            text.push_str("These files would be committed on a new branch and opened as a pull request:\n");
            for f in &changes.files {
                text.push_str(&format!("{} {}\n", status_word(&f.status), f.path));
            }
        }
        if !changes.left_out.is_empty() {
            text.push_str("\nLeft out because they look secret (never committed):\n");
            for f in changes.left_out.iter().take(MAX_FILES) {
                text.push_str(&format!("{f}\n"));
            }
        }
        let others = self.shared_folder(&dir);
        if !others.is_empty() {
            text.push_str(&format!(
                "\nThis folder is also {}'s project: the list may include their edits, not only yours.\n",
                others.join(", ")
            ));
        }
        if changes.files.is_empty() || changes.files.len() > MAX_FILES {
            self.reply_only(chat, None, text.trim_end()).await;
            return;
        }
        text.push_str("\nNothing else is touched, and your working folder stays exactly as it is.");
        let title: String = prompt_text.lines().next().unwrap_or("").chars().take(70).collect();
        let title = if title.trim().is_empty() {
            "Changes from Telegram".to_string()
        } else {
            title
        };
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
                fingerprint: changes.fingerprint,
                files: changes.files,
            },
        )
        .await;
    }

    /// The tap on the card.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn open_pr_tap(
        self: &Arc<Self>,
        who: &Who,
        chat: i64,
        session: &str,
        title: &str,
        fingerprint: &str,
        files: &[Entry],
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
        // One PR operation per folder at a time.
        let lock = self.dir_lock(&dir);
        let _guard = lock.lock().await;
        // Never while any turn is queued or running (anybody's): a turn could be editing these files right now.
        if !self.store.pending()?.is_empty() {
            return Ok("A turn is queued or running, so the files may still change. Try again when it has finished (the card is used up; the next build turn offers a new one).".into());
        }
        // The folder must still hold exactly what the card showed.
        match github::changes(&dir).await {
            Ok(c) if c.fingerprint == fingerprint && c.files == files => {}
            Ok(_) => return Ok(
                "The files changed since that card, so nothing was pushed. The next build turn offers a fresh card."
                    .into(),
            ),
            Err(e) => return Ok(format!("Could not check the folder: {e}")),
        }
        let branch = format!("telegram/{}", crate::store::now_ms());
        let body = "Opened from Telegram by opencode-telegram after a build session.";
        let url = match github::open_pr(&dir, files, &branch, title, body).await {
            Ok(u) => u,
            Err(e) => {
                warn!("opening a PR failed: {e:#}");
                return Ok(format!(
                    "Could not open the pull request: {e}\nYour files are untouched."
                ));
            }
        };
        info!("pull request opened from Telegram");
        let bridge = Arc::clone(self);
        let watched = url.clone();
        tokio::spawn(async move { bridge.watch_ci(chat, dir, watched).await });
        Ok(format!(
            "Opened {url}\nBranch {branch}. Your working folder is unchanged. I'll report CI here."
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
