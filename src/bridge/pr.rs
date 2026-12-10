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

/// What the model is asked, in the session's own context, to write the pull request from.
const DRAFT_PROMPT: &str = "Write the pull request for the work done in this session. Reply in exactly this format and nothing else:\n\
TITLE: <one line, under 70 characters, saying what changed (not what was asked)>\n\
## What changed\n- <bullets about the actual changes>\n\
## How tested\n- <what was really run and how it ended; write 'Not tested' if nothing was>\n\
## Open questions\n- <guesses or assumptions a reviewer should check, or 'None'>";

/// Longest PR title and body that are drafted (the body must fit one Telegram message when shown in full).
const TITLE_MAX: usize = 72;
const BODY_MAX: usize = 3200;

/// The issue number in "issue #N" (any case), if there is one.
fn issue_in_text(text: &str) -> Option<i64> {
    let lower = text.to_lowercase();
    let at = lower.find("issue #")? + "issue #".len();
    let digits: String = lower[at..].chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok().filter(|n| *n > 0)
}

/// Whether a line uses a closing keyword (close, fix or resolve in any form) next to an issue reference
/// (`#12`, `owner/repo#12` or an issue or pull request URL). GitHub would act on such a line when merged, so any line
/// that could is dropped, in whatever wording, list item or checkbox it comes.
fn closes_an_issue(line: &str) -> bool {
    let lower = line.to_lowercase();
    let reference = lower.contains("/issues/")
        || lower.contains("/pull/")
        || lower
            .match_indices('#')
            .any(|(i, _)| lower[i + 1..].chars().next().is_some_and(|c| c.is_ascii_digit()));
    reference
        && lower.split(|c: char| !c.is_alphanumeric()).any(|w| {
            [
                "close", "closes", "closed", "fix", "fixes", "fixed", "resolve", "resolves", "resolved",
            ]
            .contains(&w)
        })
}

/// Split the model's reply into a title and a body. `None` when there is no usable title or no body.
fn parse_draft(text: &str) -> Option<(String, String)> {
    let mut lines = text.trim().lines().skip_while(|l| l.trim().is_empty());
    let first = lines.next()?.trim();
    let title = first
        .strip_prefix("TITLE:")
        .or_else(|| first.strip_prefix("Title:"))?
        .trim()
        .trim_matches(['"', '`', '*'])
        .trim();
    if title.is_empty() || title.chars().count() > TITLE_MAX || closes_an_issue(title) {
        return None;
    }
    let body: Vec<&str> = lines
        // The model may not link or close issues on its own: only the bridge adds "Closes #N", from a known issue.
        .filter(|l| !closes_an_issue(l))
        .collect();
    let body = body.join("\n").trim().to_string();
    if body.is_empty() {
        return None;
    }
    let body: String = body.chars().take(BODY_MAX).collect();
    Some((title.to_string(), body))
}

/// The finished PR description: the issue link first, then the drafted sections, then where it came from.
fn build_body(issue: Option<i64>, sections: &str) -> String {
    let mut body = String::new();
    if let Some(n) = issue {
        body.push_str(&format!("Closes #{n}\n\n"));
    }
    body.push_str(sections.trim());
    body.push_str("\n\n---\n_Opened from Telegram by opencode-telegram._");
    body
}

/// Most summary lines the PR card shows; the whole text is one tap away ("Show full text").
const SUMMARY_LINES: usize = 5;

/// Characters of the card the changed-file list may take; past it the list is cut and "Show full text" sends it all.
const FILE_LIST_BUDGET: usize = 1800;
/// The same for the files left out because they look secret.
const LEFT_OUT_BUDGET: usize = 500;
/// Telegram refuses a message over 4096 characters; the card is cut short of that as a last resort.
const CARD_MAX: usize = 3900;

fn file_line(f: &Entry) -> String {
    format!("{} {}\n", status_word(&f.status), f.path)
}

/// How many of `files` fit on the card (all of them when they fit the budget).
pub(super) fn files_shown(files: &[Entry]) -> usize {
    let mut used = 0;
    for (i, f) in files.iter().enumerate() {
        used += file_line(f).chars().count();
        if used > FILE_LIST_BUDGET {
            return i;
        }
    }
    files.len()
}

/// The card's file list, cut to the budget with a note saying how many more there are.
fn file_list(files: &[Entry]) -> String {
    let shown = files_shown(files);
    let mut out: String = files[..shown].iter().map(file_line).collect();
    if shown < files.len() {
        out.push_str(&format!(
            "…and {} more (Show full text lists every file)\n",
            files.len() - shown
        ));
    }
    out
}

/// Every file the tap would commit, for "Show full text" when the card's list was cut.
pub(super) fn all_files_text(files: &[Entry]) -> String {
    format!(
        "All {} files that would be committed:\n{}",
        files.len(),
        files.iter().map(file_line).collect::<String>()
    )
}

/// A short preview of the PR text for the card: the title, the `Closes` line and the first few lines of the body
/// (headings, blank lines and the footer skipped). The exact text is sent only when asked for.
fn compact_preview(title: &str, body: &str) -> String {
    let mut out = format!("Pull request (draft): {title}\n");
    let mut summary = Vec::new();
    let mut hidden = 0;
    for line in body.lines() {
        let line = line.trim();
        if line == "---" {
            break;
        }
        if line.starts_with("Closes #") {
            out.push_str(line);
            out.push('\n');
        } else if !line.is_empty() && !line.starts_with('#') {
            if summary.len() < SUMMARY_LINES {
                let short: String = line.chars().take(160).collect();
                summary.push(if short.len() < line.len() {
                    format!("{short}…")
                } else {
                    short
                });
            } else {
                hidden += 1;
            }
        }
    }
    for l in summary {
        out.push_str(&l);
        out.push('\n');
    }
    if hidden > 0 {
        out.push_str(&format!("(+{hidden} more lines: tap Show full text)\n"));
    }
    out
}

/// The exact text "Show full text" sends: what the tap will post.
pub(super) fn full_pr_text(title: &str, body: &str) -> String {
    format!("Pull request text (this is exactly what will be posted):\n\nTitle: {title}\n\n{body}")
}

/// The card's lines about where the PR goes, with a warning when the folder's branch is not simply on top of it.
fn base_note(b: &github::Base) -> String {
    let mut s = format!("\nThe pull request goes to {}.", b.branch);
    if b.ahead > 0 {
        s.push_str(&format!(
            "\n⚠️ The checked-out branch {} has {} commit(s) that are not on {}. They would be part of this pull request too.",
            b.checked_out, b.ahead, b.branch
        ));
    }
    if b.behind > 0 {
        s.push_str(&format!(
            "\n⚠️ The folder is {} commit(s) behind {} on GitHub, so this starts from older code. If the PR shows conflicts, merge {} into the folder's branch first.",
            b.behind, b.branch, b.branch
        ));
    }
    s.push('\n');
    s
}

/// A warning when many of the new files look generated or like tool settings, which are easy to commit by accident.
fn generated_warning(files: &[Entry]) -> Option<String> {
    let odd: Vec<&str> = files
        .iter()
        .filter(|f| f.status == "A")
        .map(|f| f.path.as_str())
        .filter(|p| {
            let name = p.rsplit('/').next().unwrap_or(p);
            name.ends_with(".uid")
                || name.ends_with(".import")
                || name.starts_with("opencode.json")
                || p.contains("/.godot/")
                || p.starts_with(".godot/")
        })
        .collect();
    if odd.is_empty() {
        return None;
    }
    Some(format!(
        "Check these: {} of the new files look generated or are tool settings ({}). If they don't belong in the pull request, tap No thanks, remove them and ask for a new card.",
        odd.len(),
        odd.iter().take(3).copied().collect::<Vec<_>>().join(", ")
    ))
}

impl Bridge {
    /// The project folder of `session` if it is one of the owner's configured projects.
    pub(super) async fn pr_dir(&self, session: &str) -> Option<PathBuf> {
        let dir = self.oc_s(session).get_session(session).await.ok()?.location?.directory;
        let o = &self.cfg.opencode;
        let known = std::iter::once(&o.project_dir).chain(o.projects.iter().map(|(_, d)| d));
        known
            .into_iter()
            .any(|d| d.as_path() == Path::new(&dir))
            .then(|| PathBuf::from(dir))
    }

    /// The branch configured for PRs from `dir` (`opencode.pr_base`), if any; otherwise the default branch is used.
    fn pr_base_of(&self, dir: &Path) -> Option<&str> {
        self.cfg
            .opencode
            .pr_base
            .iter()
            .find(|(d, _)| d.as_path() == dir)
            .map(|(_, b)| b.as_str())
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
    pub(super) async fn offer_pr(&self, who: &Who, chat: i64, session: &str, prompt_text: &str, since_ms: i64) {
        if !who.is_owner() {
            return;
        }
        let Some(dir) = self.pr_dir(session).await else { return };
        let changes = match github::changes(&dir).await {
            Ok(c) if !c.files.is_empty() || !c.left_out.is_empty() => c,
            _ => return,
        };
        // New or edited files that were already like that before this session are leftovers: shown, never committed.
        let (fresh, older) = match github::split_older(&dir, &changes.files, since_ms).await {
            Ok(x) => x,
            Err(_) => return,
        };
        let mut changes = changes;
        changes.files = fresh;
        if changes.files.is_empty() {
            if !older.is_empty() {
                self.reply_only(
                    chat,
                    None,
                    &format!(
                        "Not offering a pull request: the only changes are {} file(s) that were already new or edited before this session (such as {}).",
                        older.len(),
                        older.iter().take(3).map(|f| f.path.as_str()).collect::<Vec<_>>().join(", ")
                    ),
                )
                .await;
            }
            return;
        }
        if let Ok(Some(url)) = github::open_pr_of_current_branch(&dir).await {
            self.reply_only(
                chat,
                None,
                &format!("Not opening a second pull request: this branch already has one ({url}). Push these changes to that branch from a terminal."),
            )
            .await;
            return;
        }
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
        let base = match github::pr_base(&dir, self.pr_base_of(&dir)).await {
            Ok(b) => b,
            Err(e) => {
                self.reply_only(chat, None, &format!("Not offering a pull request: {e}"))
                    .await;
                return;
            }
        };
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
            text.push_str(&format!(
                "These {} file(s) would be committed on a new branch and opened as a pull request:\n",
                changes.files.len()
            ));
            text.push_str(&file_list(&changes.files));
        }
        if !older.is_empty() {
            text.push_str(&format!(
                "\nNot included: {} file(s) that were already new or edited before this session started ({}).\n",
                older.len(),
                older
                    .iter()
                    .take(3)
                    .map(|f| f.path.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if !changes.left_out.is_empty() {
            text.push_str("\nLeft out because they look secret (never committed):\n");
            let mut used = 0;
            for (i, f) in changes.left_out.iter().enumerate() {
                used += f.chars().count() + 1;
                if used > LEFT_OUT_BUDGET {
                    text.push_str(&format!("…and {} more\n", changes.left_out.len() - i));
                    break;
                }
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
        text.push_str(&base_note(&base));
        text.push_str("\nNothing else is touched, and your working folder stays exactly as it is.");
        let issue = self.issue_for(session, prompt_text);
        let (title, body, drafted) = self.draft_pr(session, &dir, issue, &changes.files, prompt_text).await;
        let mut preview = compact_preview(&title, &body);
        if !drafted {
            preview.push_str("(I could not draft this from the session, so it is generic. Cancel and ask the session to describe its work, or edit the PR on GitHub afterwards.)\n");
        }
        text = format!("{preview}\n{text}");
        if text.chars().count() > CARD_MAX {
            text = text.chars().take(CARD_MAX).collect::<String>() + "…";
        }
        if let Some(w) = generated_warning(&changes.files) {
            text.push_str(&format!("\n{w}\n"));
        }
        let rows: Vec<Vec<Button>> = vec![
            vec![
                ("✅ Push and open a PR".into(), "c:p:0".into()),
                ("No thanks".into(), "c:p:1".into()),
            ],
            vec![("📄 Show full text".into(), "c:p:2".into())],
        ];
        self.send_card(
            who,
            chat,
            None,
            &text,
            &rows,
            &Card::OpenPr {
                session: session.to_string(),
                base: base.branch,
                head: base.head,
                title,
                body,
                since_ms,
                fingerprint: changes.fingerprint,
                files: changes.files,
            },
        )
        .await;
    }

    /// The GitHub issue this session is working on: the one it was spawned from, else "issue #N" in the prompt.
    fn issue_for(&self, session: &str, prompt_text: &str) -> Option<i64> {
        let stored = self
            .store
            .get(&super::issue::issue_number_key(session))
            .ok()
            .flatten()
            .and_then(|v| v.parse::<i64>().ok())
            .filter(|n| *n > 0);
        stored.or_else(|| issue_in_text(prompt_text))
    }

    /// A title and body for the pull request, written by the session's own model from what it did (`generate` adds
    /// nothing to the session's history). Falls back to a plain text built from the file list when that fails.
    /// The last value says whether the model's draft was used.
    async fn draft_pr(
        &self,
        session: &str,
        dir: &Path,
        issue: Option<i64>,
        files: &[Entry],
        prompt_text: &str,
    ) -> (String, String, bool) {
        let prompt = match github::pr_template(dir).await {
            Some(t) => format!(
                "{DRAFT_PROMPT}\n\nThis repository has a pull request template. Use its headings and checklist instead of the sections above, with no section left blank, and tick only the checklist items that are true (leave the others unticked and say why). The template:\n\n{t}"
            ),
            None => DRAFT_PROMPT.to_string(),
        };
        let drafted = match self.oc_s(session).generate(session, &prompt).await {
            Ok(text) => parse_draft(&text),
            Err(e) => {
                warn!("drafting the PR text failed: {e}");
                None
            }
        };
        match drafted {
            Some((title, body)) => (title, build_body(issue, &body), true),
            None => {
                let first: String = prompt_text.lines().next().unwrap_or("").chars().take(60).collect();
                let title = if first.trim().is_empty() {
                    "Changes from Telegram".to_string()
                } else {
                    format!("Changes: {}", first.trim())
                };
                let list: String = files
                    .iter()
                    .take(30)
                    .map(|f| format!("- {} {}\n", status_word(&f.status), f.path))
                    .collect();
                (
                    title,
                    build_body(issue, &format!("## What changed\n{list}\n## How tested\nNot stated.")),
                    false,
                )
            }
        }
    }

    /// The tap on the card.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn open_pr_tap(
        self: &Arc<Self>,
        who: &Who,
        chat: i64,
        session: &str,
        base: &str,
        head: &str,
        title: &str,
        body: &str,
        since_ms: i64,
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
            Ok(c)
                if c.fingerprint == fingerprint
                    && github::split_older(&dir, &c.files, since_ms)
                        .await
                        .is_ok_and(|(fresh, _)| fresh == files) => {}
            Ok(_) => return Ok(
                "The files changed since that card, so nothing was pushed. The next build turn offers a fresh card."
                    .into(),
            ),
            Err(e) => return Ok(format!("Could not check the folder: {e}")),
        }
        let branch = format!("telegram/{}", crate::store::now_ms());
        // Cards from before the base and commit were stored target the configured or default branch, never the
        // checked-out one, and only when no commits would ride along unannounced.
        let (base, head) = if base.is_empty() || head.is_empty() {
            match github::pr_base(&dir, self.pr_base_of(&dir)).await {
                Ok(b) if b.ahead == 0 => (b.branch, b.head),
                Ok(b) => {
                    return Ok(format!(
                        "The folder's branch has {} commit(s) that are not on {}, and this older card didn't say so. Nothing was pushed; the next build turn offers a fresh card.",
                        b.ahead, b.branch
                    ));
                }
                Err(e) => {
                    return Ok(format!(
                        "Could not open the pull request: {e}\nYour files are untouched."
                    ));
                }
            }
        } else {
            (base.to_string(), head.to_string())
        };
        let url = match github::open_pr(&dir, files, &branch, &base, &head, title, body).await {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn e(path: &str, status: &str) -> Entry {
        Entry {
            path: path.into(),
            status: status.into(),
        }
    }

    #[test]
    fn a_draft_is_split_into_title_and_body() {
        let (t, b) =
            parse_draft("TITLE: Add picker tabs\n## What changed\n- tabs\n## How tested\n- ran tests").unwrap();
        assert_eq!(t, "Add picker tabs");
        assert!(b.starts_with("## What changed") && b.contains("ran tests"));
    }

    #[test]
    fn a_draft_without_a_title_or_body_is_refused() {
        assert!(parse_draft("## What changed\n- x").is_none());
        assert!(parse_draft("TITLE: Only a title").is_none());
        assert!(parse_draft(&format!("TITLE: {}\n- x", "x".repeat(80))).is_none());
    }

    #[test]
    fn the_model_cannot_close_issues_on_its_own() {
        let (_, b) = parse_draft(
            "TITLE: T\n## What changed\n- real\nCloses #999\n- Fixes #5\n- fixed the fix button\nFixed #5\nThis closes #5\n- [x] Closes #5\nFixes https://github.com/o/r/issues/5\nresolves o/r#7",
        )
        .unwrap();
        assert!(
            !b.contains("999") && !b.contains("#5") && !b.contains("issues/5") && !b.contains("#7"),
            "{b}"
        );
        assert!(b.contains("real") && b.contains("fixed the fix button"));
        // The title is also the commit message, so it gets the same treatment.
        assert!(parse_draft("TITLE: Fixes #5 for good\n- x").is_none());
    }

    #[test]
    fn the_body_links_a_known_issue_and_says_where_it_came_from() {
        let b = build_body(Some(299), "## What changed\n- x");
        assert!(b.starts_with("Closes #299\n\n## What changed"));
        assert!(b.ends_with("_Opened from Telegram by opencode-telegram._"));
        assert!(!build_body(None, "x").contains("Closes"));
    }

    #[test]
    fn an_issue_number_is_found_in_the_prompt() {
        assert_eq!(issue_in_text("Begin work on Issue #266 now"), Some(266));
        assert_eq!(issue_in_text("fix #12"), None);
        assert_eq!(issue_in_text("issue #0"), None);
    }

    #[test]
    fn the_card_preview_is_short_and_keeps_the_closes_line() {
        let body = build_body(
            Some(7),
            "## What changed\n- a\n- b\n- c\n- d\n- e\n- f\n## How tested\n- cargo test",
        );
        let p = compact_preview("Fix it", &body);
        assert!(p.starts_with("Pull request (draft): Fix it\nCloses #7\n"), "{p}");
        assert_eq!(p.lines().count(), 3 + SUMMARY_LINES, "{p}");
        assert!(p.ends_with("(+2 more lines: tap Show full text)\n"), "{p}");
        assert!(
            !p.contains("##") && !p.contains("Opened from Telegram") && !p.contains("- f"),
            "{p}"
        );
        assert!(full_pr_text("Fix it", &body).ends_with(&body));
    }

    #[test]
    fn a_long_file_list_is_cut_on_the_card_and_sent_whole_on_request() {
        let files: Vec<Entry> = (0..60)
            .map(|i| e(&format!("src/some/deep/folder/file_{i:02}.rs"), "M"))
            .collect();
        let shown = files_shown(&files);
        assert!(shown > 0 && shown < 60);
        let list = file_list(&files);
        assert!(list.chars().count() < FILE_LIST_BUDGET + 100, "{}", list.len());
        assert!(list.ends_with(&format!("…and {} more (Show full text lists every file)\n", 60 - shown)));
        let all = all_files_text(&files);
        assert!(all.contains("file_00.rs") && all.contains("file_59.rs"));
        assert_eq!(files_shown(&files[..3]), 3, "a short list is shown whole");
    }

    #[test]
    fn generated_new_files_are_flagged() {
        let files = [
            e("a.gd", "A"),
            e("a.gd.uid", "A"),
            e("opencode.json", "A"),
            e("b.gd.uid", "M"),
        ];
        let w = generated_warning(&files).unwrap();
        assert!(w.contains("2 of the new files") && w.contains("a.gd.uid"), "{w}");
        assert!(generated_warning(&[e("a.gd", "A")]).is_none());
    }
}
