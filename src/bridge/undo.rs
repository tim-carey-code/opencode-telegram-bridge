//! `/undo`: put back the files a build turn changed and drop that turn from the session, using OpenCode's snapshot
//! and revert support. OpenCode's revert restores every file the turn touched to its pre-turn state without looking
//! at what is on disk now, so the bridge only offers it when it is provably safe, and refuses otherwise:
//!
//! - owner only, and only for a **build** turn the bridge itself recorded (a plan turn can have "seen" other people's
//!   changes, which a revert would then undo);
//! - the session's newest message is still the end of that turn (nothing was added since, by Telegram or the TUI);
//! - nobody else used the folder from the turn's start on: no other prompt of any bridge session and no session of any
//!   client in that folder was active since;
//! - every file the turn changed (the union of OpenCode's per-step snapshot lists) still has exactly the content it
//!   had when the turn ended, so no later edit, deletion or new file can be overwritten.
//!
//! The card lists exactly those files and needs a tap; the tap runs every check again under the session lock.

use std::path::{Component, Path};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::cards::Card;
use super::{Bridge, Who};
use crate::store::Prompt;
use crate::telegram::Button;

/// Most files an undo may touch; more than this can't be reviewed on a phone.
const MAX_FILES: usize = 60;
/// How many recent prompts of a session are looked at for the one to undo.
const LOOKBACK: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct FileState {
    pub path: String,
    /// SHA-256 of the content, `-` when the file does not exist, `dir` for a folder.
    pub hash: String,
}

/// What the bridge saw when a build turn ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct TurnRecord {
    pub dir: String,
    /// The git work tree's top folder: OpenCode's file paths are relative to it, not to `dir`. Empty in records
    /// made before this was tracked, which are refused.
    #[serde(default)]
    pub root: String,
    /// When the turn was handed to OpenCode (epoch ms).
    pub started_ms: i64,
    /// The session's newest message when the turn ended.
    pub last_message_id: String,
    pub files: Vec<FileState>,
}

fn record_key(prompt_id: i64) -> String {
    format!("turn:{prompt_id}")
}

fn undone_key(prompt_id: i64) -> String {
    format!("undone:{prompt_id}")
}

/// A relative path that stays inside its folder.
fn safe_relative(path: &str) -> bool {
    let p = Path::new(path);
    !path.is_empty() && p.is_relative() && p.components().all(|c| matches!(c, Component::Normal(_)))
}

/// The content hash of each of `paths` under `dir` right now.
pub(super) fn hash_files(dir: &Path, paths: &[String]) -> Result<Vec<FileState>> {
    let mut out = Vec::new();
    for path in paths {
        anyhow::ensure!(safe_relative(path), "unexpected path in a turn's file list");
        let full = dir.join(path);
        let hash = match std::fs::symlink_metadata(&full) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => "-".to_string(),
            Err(e) => return Err(e.into()),
            Ok(m) if m.is_dir() => "dir".to_string(),
            Ok(m) if m.file_type().is_symlink() => {
                format!("link:{}", std::fs::read_link(&full)?.to_string_lossy())
            }
            Ok(_) => format!("{:x}", Sha256::digest(std::fs::read(&full)?)),
        };
        out.push(FileState {
            path: path.clone(),
            hash,
        });
    }
    Ok(out)
}

/// The files whose content differs from what was recorded.
pub(super) fn changed_since(recorded: &[FileState], now: &[FileState]) -> Vec<String> {
    recorded
        .iter()
        .zip(now)
        .filter(|(a, b)| a != b)
        .map(|(a, _)| a.path.clone())
        .collect()
}

/// Whether `path` exists as a non-folder and was last modified well before `started_ms`, so the turn can't have
/// written it. (Two seconds of slack for coarse file system clocks.)
fn older_than(path: &Path, started_ms: i64) -> bool {
    let Ok(m) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if m.is_dir() {
        return false;
    }
    let Ok(modified) = m.modified() else { return true };
    let ms = modified
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    ms < started_ms - 2000
}

/// Whether any folder between `root` and a path (not the file itself) is a symlink. A revert or a copy would then
/// act on whatever the link points at, possibly outside the project, so such turns are never undone.
fn goes_through_symlink(root: &Path, path: &str) -> bool {
    let mut cur = root.to_path_buf();
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            break;
        }
        cur.push(part);
        match std::fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => return true,
            Ok(_) => {}
            Err(_) => return false, // nothing there (a created or deleted folder): nothing to follow
        }
    }
    false
}

/// Most bytes of files copied aside before one undo.
const BACKUP_CAP: u64 = 100 * 1024 * 1024;
/// Backups are kept this long.
const BACKUP_KEEP_SECS: u64 = 7 * 24 * 3600;

/// Copy the files an undo is about to change into a new folder next to the database (outside every project, owner
/// only), and drop copies older than a week. Returns the folder's name. Errors (including over the size cap) stop the undo.
fn back_up(db: &Path, root: &Path, files: &[FileState], stamp: i64) -> Result<String> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let base = db.parent().unwrap_or(Path::new(".")).join("undo-backups");
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&base)?;
    // Prune old copies.
    if let Ok(rd) = std::fs::read_dir(&base) {
        for e in rd.flatten() {
            let old = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age.as_secs() > BACKUP_KEEP_SECS);
            if old {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
    let name = format!("{stamp}");
    let dest = base.join(&name);
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dest)?;
    let mut total = 0u64;
    let mut links = String::new();
    for f in files {
        anyhow::ensure!(
            !goes_through_symlink(root, &f.path),
            "a file of this turn is reached through a symlinked folder"
        );
        let src = root.join(&f.path);
        let Ok(m) = std::fs::symlink_metadata(&src) else {
            continue;
        };
        let target = dest.join(&f.path);
        if let Some(parent) = target.parent() {
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(parent)?;
        }
        if m.file_type().is_symlink() {
            // Only noted, never recreated: a copy of a link would make later writes go through it.
            links.push_str(&format!("{} -> {}\n", f.path, std::fs::read_link(&src)?.display()));
        } else if m.is_file() {
            total += m.len();
            anyhow::ensure!(
                total <= BACKUP_CAP,
                "the files are too large to copy aside first (over 100 MB)"
            );
            std::fs::copy(&src, &target)?;
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600))?;
        }
    }
    if !links.is_empty() {
        std::fs::write(dest.join("symlinks.txt"), links)?;
    }
    Ok(name)
}

/// Every path, resolved against `root`, lies inside the project folder `dir`.
fn all_inside(root: &Path, dir: &Path, paths: &[String]) -> bool {
    let (Ok(root), Ok(dir)) = (root.canonicalize(), dir.canonicalize()) else {
        return false;
    };
    paths.iter().all(|p| safe_relative(p) && root.join(p).starts_with(&dir))
}

const MOVED_ON: &str = "The session has moved on since that turn.";

impl Bridge {
    /// Remember what a finished build turn left behind. Only for the owner's build turns; never fails the turn.
    pub(super) async fn record_turn(&self, session: &str, prompt: &Prompt, started_ms: i64) {
        let result: Result<()> = async {
            let Some(after) = self
                .oc_s(session)
                .messages_after(session, &prompt.oc_message_id)
                .await?
            else {
                return Ok(());
            };
            let Some(last) = after.last() else { return Ok(()) };
            let mut paths: Vec<String> = after
                .iter()
                .filter(|m| m.kind == "assistant")
                .filter_map(|m| m.snapshot.as_ref())
                .flat_map(|s| s.files.iter().cloned())
                .collect();
            paths.sort();
            paths.dedup();
            let Some(dir) = self
                .oc_s(session)
                .get_session(session)
                .await?
                .location
                .map(|l| l.directory)
            else {
                return Ok(());
            };
            if paths.is_empty() || paths.len() > MAX_FILES {
                return Ok(());
            }
            // OpenCode reports paths relative to the git work tree's top, which can sit above the project folder.
            // No git root, no record: without it the paths can't be resolved the way OpenCode does.
            let root = crate::github::top_of(Path::new(&dir)).await?;
            if !all_inside(&root, Path::new(&dir), &paths) {
                tracing::warn!("a turn's files do not resolve inside the project folder; /undo not offered");
                return Ok(());
            }
            // Files OpenCode lists only because they stopped being ignored (a `.gitignore` edit, a file that shrank
            // under its size limit) look "created by the turn", and a revert would delete them. Never offer a turn
            // that edited an ignore file or listed a file that is older than the turn itself.
            if paths.iter().any(|p| p.rsplit('/').next() == Some(".gitignore")) {
                tracing::warn!("a turn edited .gitignore; /undo not offered");
                return Ok(());
            }
            if paths.iter().any(|p| goes_through_symlink(&root, p)) {
                tracing::warn!("a turn's files go through a symlinked folder; /undo not offered");
                return Ok(());
            }
            if paths.iter().any(|p| older_than(&root.join(p), started_ms)) {
                tracing::warn!("a turn lists a file it did not write; /undo not offered");
                return Ok(());
            }
            let files = hash_files(&root, &paths)?;
            // A folder (a nested repo the turn cloned, or a file it replaced by a folder) is restored by deleting it
            // whole, and its contents aren't hashed, so such a turn is never offered for undo.
            if files.iter().any(|f| f.hash == "dir") {
                tracing::warn!("a turn's files include a folder; /undo not offered");
                return Ok(());
            }
            let record = TurnRecord {
                root: root.to_string_lossy().into_owned(),
                dir,
                started_ms,
                last_message_id: last.id.clone(),
                files,
            };
            self.store
                .set(&record_key(prompt.id), &serde_json::to_string(&record)?)?;
            Ok(())
        }
        .await;
        if let Err(e) = result {
            tracing::warn!("could not record the turn for /undo: {e:#}");
        }
    }

    /// Every check, in order. `Ok` carries the prompt and what was recorded; `Err` is the reason to show.
    async fn undo_check(&self, who: &Who, session: &str) -> Result<(Prompt, TurnRecord), String> {
        let internal = |e: &dyn std::fmt::Display| {
            format!(
                "Can't check that safely right now: {}",
                crate::dashboard::scrub(&e.to_string(), "")
            )
        };
        if !who.is_owner() {
            return Err("Only the bot's owner can use /undo.".into());
        }
        if self.session_busy(session).await {
            return Err("A turn is queued or running in this session. /stop it first, then /undo.".into());
        }
        if !self.is_build(session).await.map_err(|e| internal(&e))? {
            return Err("/undo only works in a build session (see /mode).".into());
        }
        // The newest finished prompt that was not already undone.
        let prompts = self.store.finished_in(session, LOOKBACK).map_err(|e| internal(&e))?;
        let mut newest = None;
        for p in prompts {
            if self.store.get(&undone_key(p.id)).map_err(|e| internal(&e))?.is_none() {
                newest = Some(p);
                break;
            }
        }
        let Some(prompt) = newest else {
            return Err("Nothing to undo in this session.".into());
        };
        let Some(record) = self
            .store
            .get(&record_key(prompt.id))
            .map_err(|e| internal(&e))?
            .and_then(|r| serde_json::from_str::<TurnRecord>(&r).ok())
        else {
            return Err(
                "The last turn isn't one I recorded as a build turn that changed files, so I won't undo it.".into(),
            );
        };
        // Only that turn: nothing newer in the session (a later Telegram turn, or one from the TUI).
        match self.oc_s(session).newest_message_id(session).await {
            Ok(Some(id)) if id == record.last_message_id => {}
            Ok(_) => return Err(format!("{MOVED_ON} /undo only reverts the very last turn.")),
            Err(e) => return Err(internal(&e)),
        }
        // Nobody else worked in the folder since the turn started.
        if self
            .store
            .other_prompts_since(session, record.started_ms)
            .map_err(|e| internal(&e))?
            > 0
        {
            return Err("Another session or person ran prompts while or after this turn ran, so their changes could be mixed in. Not undoing.".into());
        }
        // A prompt that started before the turn may still be running in another session.
        let others_pending = self
            .store
            .pending()
            .map_err(|e| internal(&e))?
            .iter()
            .any(|p| p.session_id.as_deref() != Some(session));
        let others_running = self
            .backends
            .owner()
            .active_sessions()
            .await
            .map_err(|e| internal(&e))?
            .iter()
            .any(|s| s != session);
        if others_pending || others_running {
            return Err("Another prompt or session is running, and its changes could be mixed in. Try again when everything is idle.".into());
        }
        // A long shell command that OpenCode moved to the background is not an active session.
        if self.backends.owner().running_jobs().await.map_err(|e| internal(&e))? > 0 {
            return Err("A background job is still running in OpenCode (for example a long build), and its changes could be mixed in. Not undoing.".into());
        }
        let sessions = self
            .backends
            .owner()
            .all_sessions(&record.dir)
            .await
            .map_err(|e| internal(&e))?;
        if sessions
            .iter()
            .any(|s| s.id != session && s.time.updated >= record.started_ms as f64)
        {
            return Err("Another OpenCode session in this folder was active since this turn started, so its changes could be mixed in. Not undoing.".into());
        }
        if record.root.is_empty()
            || !all_inside(
                Path::new(&record.root),
                Path::new(&record.dir),
                &record.files.iter().map(|f| f.path.clone()).collect::<Vec<_>>(),
            )
        {
            return Err("I can't tell where that turn's files are on disk. Not undoing.".into());
        }
        if record
            .files
            .iter()
            .any(|f| goes_through_symlink(Path::new(&record.root), &f.path))
        {
            return Err("One of that turn's files is now reached through a symlinked folder. Not undoing.".into());
        }
        // Every file still exactly as the turn left it.
        let paths: Vec<String> = record.files.iter().map(|f| f.path.clone()).collect();
        let now = hash_files(Path::new(&record.root), &paths).map_err(|e| internal(&e))?;
        if now.iter().any(|f| f.hash == "dir") || record.files.iter().any(|f| f.hash == "dir") {
            return Err(
                "One of that turn's paths is a folder now, and undoing would delete everything inside it. Not undoing."
                    .into(),
            );
        }
        let changed = changed_since(&record.files, &now);
        if !changed.is_empty() {
            let dir = &record.dir;
            let shown: Vec<String> = changed
                .iter()
                .take(10)
                .map(|p| crate::dashboard::scrub(p, dir))
                .collect();
            return Err(format!(
                "These files changed after the turn, and undoing would overwrite those changes: {}. Not undoing.",
                shown.join(", ")
            ));
        }
        Ok((prompt, record))
    }

    pub(super) async fn undo_card(&self, who: &Who, chat: i64, reply_to: Option<i64>) -> Result<()> {
        let session = self.current_session(who)?;
        let (prompt, record) = match self.undo_check(who, &session).await {
            Ok(ok) => ok,
            Err(why) => {
                self.reply_only(chat, reply_to, &why).await;
                return Ok(());
            }
        };
        let mut lines: Vec<String> = record
            .files
            .iter()
            .take(40)
            .map(|f| {
                let what = if f.hash == "-" { "(deleted by the turn)" } else { "" };
                format!("{} {what}", crate::dashboard::scrub(&f.path, &record.dir))
                    .trim_end()
                    .to_string()
            })
            .collect();
        if record.files.len() > 40 {
            lines.push(format!("… and {} more", record.files.len() - 40));
        }
        let label = self.session_label(&session).await;
        let text = format!(
            "Undo the last turn of {label}?\nThese files go back to how they were before that turn (files it created are \
             removed, files it deleted come back):\n{}\n\nThe turn (your prompt and the answer) is removed from the session. \
             I checked that nothing else touched those files since, but I can't see edits made by an editor or by an OpenCode \
             session in a parent or child folder during the turn: those would be reverted too. This can't be undone.",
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
                message_id: prompt.oc_message_id,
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
        // Also one at a time with a PR being opened from the same folder.
        let dir_lock = self.pr_dir(session).await.map(|d| self.dir_lock(&d));
        let _dir_guard = match &dir_lock {
            Some(l) => Some(l.lock().await),
            None => None,
        };
        let (prompt, record) = match self.undo_check(who, session).await {
            Ok(ok) => ok,
            Err(why) => return Ok(why),
        };
        // Only the turn the card showed.
        if prompt.oc_message_id != message_id {
            return Ok("The session has moved on since that card. Send /undo again.".into());
        }
        // Copies first, so nothing the revert does is permanent.
        let backup = match back_up(
            &self.cfg.database,
            Path::new(&record.root),
            &record.files,
            crate::store::now_ms(),
        ) {
            Ok(name) => name,
            Err(e) => {
                return Ok(format!(
                    "I couldn't copy the files aside first, so I did not undo anything: {e}"
                ));
            }
        };
        if let Err(e) = self.oc_s(session).revert_stage(session, message_id).await {
            return Ok(format!(
                "OpenCode could not put the files back: {e}. Some files may already be back; check the folder before trying again."
            ));
        }
        // Recorded as soon as the files are back, so a second /undo never lists this turn again.
        self.store.set(&undone_key(prompt.id), "1")?;
        if let Err(e) = self.oc_s(session).revert_commit(session).await {
            return Ok(format!(
                "The files were put back, but OpenCode could not drop the turn from the history: {e}"
            ));
        }
        Ok(format!(
            "Undone: the files the turn listed are back as they were, and that turn is gone from the session. Git commits, branches and stashes the turn made are not undone, and neither is a pull request already opened. Copies of those files as they were just before are in `undo-backups/{backup}` next to the bot's database, kept for a week."
        ))
    }

    /// A turn is queued for, active in, or running in `session`.
    async fn session_busy(&self, session: &str) -> bool {
        let queued = self
            .store
            .pending()
            .map(|p| p.iter().any(|p| p.session_id.as_deref() == Some(session)))
            .unwrap_or(true);
        queued || self.oc_s(session).is_running(session).await.unwrap_or(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir_with(files: &[(&str, &str)]) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        for (p, c) in files {
            let full = d.path().join(p);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, c).unwrap();
        }
        d
    }

    fn state(d: &Path, paths: &[&str]) -> Vec<FileState> {
        hash_files(d, &paths.iter().map(|p| p.to_string()).collect::<Vec<_>>()).unwrap()
    }

    #[test]
    fn unchanged_files_pass_and_later_edits_deletions_and_creations_are_caught() {
        let d = dir_with(&[("a.txt", "one"), ("sub/b.txt", "two")]);
        let at_turn_end = state(d.path(), &["a.txt", "sub/b.txt", "new.txt"]);
        assert!(changed_since(&at_turn_end, &state(d.path(), &["a.txt", "sub/b.txt", "new.txt"])).is_empty());
        // Edited later.
        std::fs::write(d.path().join("a.txt"), "one, edited by someone").unwrap();
        // Deleted later.
        std::fs::remove_file(d.path().join("sub/b.txt")).unwrap();
        // A file the turn had deleted (absent at the end) was created again by someone else.
        std::fs::write(d.path().join("new.txt"), "theirs").unwrap();
        let changed = changed_since(&at_turn_end, &state(d.path(), &["a.txt", "sub/b.txt", "new.txt"]));
        assert_eq!(changed, ["a.txt", "sub/b.txt", "new.txt"]);
    }

    #[test]
    fn a_file_changed_and_changed_back_is_still_the_same_and_a_symlink_swap_is_caught() {
        let d = dir_with(&[("a.txt", "one")]);
        let before = state(d.path(), &["a.txt"]);
        std::fs::write(d.path().join("a.txt"), "other").unwrap();
        std::fs::write(d.path().join("a.txt"), "one").unwrap();
        assert!(changed_since(&before, &state(d.path(), &["a.txt"])).is_empty());
        #[cfg(unix)]
        {
            std::fs::remove_file(d.path().join("a.txt")).unwrap();
            std::os::unix::fs::symlink("/etc/passwd", d.path().join("a.txt")).unwrap();
            assert_eq!(changed_since(&before, &state(d.path(), &["a.txt"])), ["a.txt"]);
        }
    }

    #[test]
    fn paths_that_leave_the_folder_are_refused() {
        let d = dir_with(&[]);
        for bad in ["../x", "/etc/passwd", "", "a/../../b"] {
            assert!(hash_files(d.path(), &[bad.to_string()]).is_err(), "{bad}");
        }
        assert!(hash_files(d.path(), &["ok/file.txt".to_string()]).is_ok());
    }

    #[tokio::test]
    async fn a_project_in_a_subfolder_of_a_repo_resolves_paths_from_the_repo_root() {
        let d = dir_with(&[("sub/proj/a.txt", "one"), ("other/b.txt", "two")]);
        let git = |args: &[&str]| {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(d.path())
                    .status()
                    .unwrap()
                    .success()
            );
        };
        git(&["init", "-q"]);
        let proj = d.path().join("sub/proj");
        let root = crate::github::top_of(&proj).await.unwrap();
        assert_eq!(root.canonicalize().unwrap(), d.path().canonicalize().unwrap());
        // OpenCode reports "sub/proj/a.txt", relative to the repo root, not to the project folder.
        let paths = vec!["sub/proj/a.txt".to_string()];
        assert!(all_inside(&root, &proj, &paths));
        let before = hash_files(&root, &paths).unwrap();
        assert_ne!(before[0].hash, "-", "the file is found, not treated as absent");
        // Resolved against the project folder it would look absent, and never match.
        assert_eq!(hash_files(&proj, &paths).unwrap()[0].hash, "-");
        std::fs::write(proj.join("a.txt"), "edited").unwrap();
        assert_eq!(
            changed_since(&before, &hash_files(&root, &paths).unwrap()),
            ["sub/proj/a.txt"]
        );
        // A path in another part of the repo is outside the project: refused.
        assert!(!all_inside(&root, &proj, &["other/b.txt".to_string()]));
        assert!(!all_inside(&root, &proj, &["../x".to_string()]));
    }

    #[test]
    fn a_folder_is_recorded_as_a_folder_so_the_turn_is_not_offered() {
        let d = dir_with(&[("lib/x.txt", "x"), ("f.txt", "f")]);
        let states = hash_files(d.path(), &["lib".to_string(), "f.txt".to_string()]).unwrap();
        assert_eq!(states[0].hash, "dir");
        assert_ne!(states[1].hash, "dir");
    }

    #[test]
    fn files_older_than_the_turn_are_spotted() {
        let d = dir_with(&[("old.txt", "x"), ("new.txt", "y")]);
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(d.path().join("old.txt"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        let start = crate::store::now_ms() - 60_000;
        assert!(older_than(&d.path().join("old.txt"), start));
        assert!(!older_than(&d.path().join("new.txt"), start));
        assert!(
            !older_than(&d.path().join("missing.txt"), start),
            "a file the turn deleted is fine"
        );
    }

    #[test]
    fn backups_copy_the_files_aside_and_refuse_when_too_large() {
        let root = dir_with(&[("a.txt", "one"), ("sub/b.txt", "two")]);
        let state = tempfile::tempdir().unwrap();
        let db = state.path().join("q.sqlite3");
        let files = hash_files(root.path(), &["a.txt".into(), "sub/b.txt".into(), "gone.txt".into()]).unwrap();
        let name = back_up(&db, root.path(), &files, 5).unwrap();
        let dest = state.path().join("undo-backups").join(name);
        assert_eq!(std::fs::read_to_string(dest.join("sub/b.txt")).unwrap(), "two");
        assert!(!dest.join("gone.txt").exists());
        let big = std::fs::File::create(root.path().join("big.bin")).unwrap();
        big.set_len(BACKUP_CAP + 1).unwrap();
        let files = hash_files(root.path(), &["big.bin".into()]).unwrap();
        assert!(back_up(&db, root.path(), &files, 6).is_err());
    }

    #[test]
    fn backups_never_follow_symlinks() {
        let root = dir_with(&[("real/a.txt", "precious")]);
        let outside = dir_with(&[("victim.txt", "outside the project")]);
        // The turn swapped the folder `dir` for a symlink to somewhere else, and "listed" a file below it.
        std::os::unix::fs::symlink(outside.path(), root.path().join("dir")).unwrap();
        let state = tempfile::tempdir().unwrap();
        let db = state.path().join("q.sqlite3");
        let files = vec![
            FileState {
                path: "dir".into(),
                hash: "link:x".into(),
            },
            FileState {
                path: "dir/victim.txt".into(),
                hash: "h".into(),
            },
        ];
        assert!(goes_through_symlink(root.path(), "dir/victim.txt"));
        assert!(!goes_through_symlink(root.path(), "real/a.txt"));
        assert!(back_up(&db, root.path(), &files, 1).is_err());
        assert_eq!(
            std::fs::read_to_string(outside.path().join("victim.txt")).unwrap(),
            "outside the project",
            "the file behind the link is untouched"
        );
        // A symlink listed on its own is noted in a file, not recreated.
        let files = vec![FileState {
            path: "dir".into(),
            hash: "link:x".into(),
        }];
        let name = back_up(&db, root.path(), &files, 2).unwrap();
        let dest = state.path().join("undo-backups").join(name);
        assert!(!dest.join("dir").exists());
        assert!(
            std::fs::read_to_string(dest.join("symlinks.txt"))
                .unwrap()
                .starts_with("dir -> ")
        );
    }
}
