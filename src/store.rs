//! The persistent prompt queue (SQLite).
//!
//! Every prompt is written here before the user gets an acknowledgement, so a
//! crash or restart never loses one. Each row carries the OpenCode message ID it
//! will be (or was) submitted with, which makes resubmission idempotent.

use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};

use crate::attachments::Attachment;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Queued,
    Active,
    Done,
    Failed,
    Cancelled,
}

impl State {
    fn as_str(self) -> &'static str {
        match self {
            State::Queued => "queued",
            State::Active => "active",
            State::Done => "done",
            State::Failed => "failed",
            State::Cancelled => "cancelled",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "queued" => State::Queued,
            "active" => State::Active,
            "done" => State::Done,
            "cancelled" => State::Cancelled,
            _ => State::Failed,
        }
    }
}

/// A schedule to save.
pub struct NewSchedule<'a> {
    pub user_id: i64,
    pub chat_id: i64,
    /// The message that created it; runs reply to it.
    pub tg_message_id: i64,
    /// The project folder it runs in.
    pub dir: &'a str,
    pub kind: &'a str,
    pub interval_secs: i64,
    pub prompt: &'a str,
    pub next_run: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schedule {
    pub id: i64,
    pub user_id: i64,
    pub chat_id: i64,
    pub tg_message_id: i64,
    pub dir: String,
    /// `once`, `every` or `daily`.
    pub kind: String,
    pub interval_secs: i64,
    pub prompt: String,
    /// Epoch ms of the next run.
    pub next_run: i64,
    /// How many times it has run.
    pub runs: i64,
    /// Epoch ms it was created; part of its session ID so a reset database can't reuse an old session.
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finished {
    pub user_id: Option<i64>,
    pub scheduled: bool,
    pub failed: bool,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// Who sent the failed prompt (none: the owner, from before multiple users).
    pub user_id: Option<i64>,
    pub error: String,
    pub at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prompt {
    pub id: i64,
    pub update_id: i64,
    pub chat_id: i64,
    pub tg_message_id: i64,
    pub text: String,
    /// The OpenCode message ID used for submission (`msg_...`).
    pub oc_message_id: String,
    /// The session the prompt belongs to. Set when it is queued; only rows from older versions lack it.
    pub session_id: Option<String>,
    pub state: State,
    /// True once OpenCode accepted the prompt.
    pub submitted: bool,
    /// Who sent it. Rows from versions before multiple users have none, meaning the owner.
    pub user_id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Enqueued {
    pub prompt: Prompt,
    /// Prompts (active or queued) ahead of this one in the same session.
    pub ahead: u64,
    /// True when this Telegram update was already stored earlier.
    pub duplicate: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    pub active: bool,
    pub waiting: u64,
}

/// One photo or file message, kept until its prompt is built. Album parts share a `group_key`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaPart {
    pub update_id: i64,
    pub group_key: String,
    pub chat_id: i64,
    pub user_id: i64,
    pub tg_message_id: i64,
    pub reply_to: Option<i64>,
    /// The caption as accepted for the bot; `None` when this part was not itself meant for the bot
    /// (an album part without the @mention in a group).
    pub text: Option<String>,
    /// The Telegram file reference, as JSON (see `bridge::media`).
    pub file: String,
    /// When the group may be built: a moment after its newest part, so the rest of an album can arrive.
    pub ready_at: i64,
}

#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS prompts (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    update_id     INTEGER NOT NULL UNIQUE,
    chat_id       INTEGER NOT NULL,
    tg_message_id INTEGER NOT NULL,
    text          TEXT    NOT NULL,
    oc_message_id TEXT    NOT NULL UNIQUE,
    session_id    TEXT,
    state         TEXT    NOT NULL,
    submitted     INTEGER NOT NULL DEFAULT 0,
    error         TEXT,
    created_at    INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS prompts_state ON prompts(state, id);
CREATE TABLE IF NOT EXISTS schedules (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id       INTEGER NOT NULL,
    chat_id       INTEGER NOT NULL,
    tg_message_id INTEGER NOT NULL,
    dir           TEXT    NOT NULL,
    kind          TEXT    NOT NULL,
    interval_secs INTEGER NOT NULL,
    prompt        TEXT    NOT NULL,
    next_run      INTEGER NOT NULL,
    runs          INTEGER NOT NULL DEFAULT 0,
    created_at    INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS replies (
    chat_id    INTEGER NOT NULL,
    message_id INTEGER NOT NULL,
    session_id TEXT    NOT NULL,
    user_id    INTEGER,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (chat_id, message_id)
);
CREATE TABLE IF NOT EXISTS attachments (
    prompt_id INTEGER NOT NULL,
    idx       INTEGER NOT NULL,
    name      TEXT    NOT NULL,
    mime      TEXT    NOT NULL,
    data      BLOB,
    PRIMARY KEY (prompt_id, idx)
);
CREATE TABLE IF NOT EXISTS media_parts (
    update_id     INTEGER PRIMARY KEY,
    group_key     TEXT    NOT NULL,
    chat_id       INTEGER NOT NULL,
    user_id       INTEGER NOT NULL,
    tg_message_id INTEGER NOT NULL,
    reply_to      INTEGER,
    text          TEXT,
    file          TEXT    NOT NULL,
    ready_at      INTEGER NOT NULL,
    done          INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS media_parts_open ON media_parts(done, group_key);
CREATE TABLE IF NOT EXISTS kv (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
"#;

pub const KEY_SESSION: &str = "session_id";
pub const KEY_OFFSET: &str = "telegram_offset";
/// The project directory the current session belongs to.
pub const KEY_PROJECT: &str = "project_dir";
/// `/model` override as `provider/model`.
pub const KEY_MODEL: &str = "model";
/// `/effort` override (a model variant).
pub const KEY_EFFORT: &str = "effort";

/// The kv key remembering the session of one project directory.
pub fn session_key(dir: &str) -> String {
    format!("session:{dir}")
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
        }
        let conn = Connection::open(path).with_context(|| format!("cannot open queue database {}", path.display()))?;
        let store = Self::init(conn)?;
        // It holds prompts and the files sent with them: readable by this user only.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for suffix in ["", "-wal", "-shm"] {
                let mut p = path.as_os_str().to_owned();
                p.push(suffix);
                if let Ok(meta) = std::fs::symlink_metadata(&p)
                    && meta.is_file()
                {
                    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600))
                        .with_context(|| format!("cannot restrict {}", std::path::Path::new(&p).display()))?;
                }
            }
        }
        Ok(store)
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch(SCHEMA)?;
        // Added for multiple users; older databases lack it.
        for table in ["prompts", "replies"] {
            let has: bool = conn
                .prepare(&format!(
                    "SELECT 1 FROM pragma_table_info('{table}') WHERE name = 'user_id'"
                ))?
                .exists([])?;
            if !has {
                conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN user_id INTEGER"))?;
            }
        }
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    fn with<T>(&self, f: impl FnOnce(&mut Connection) -> rusqlite::Result<T>) -> Result<T> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("queue database lock poisoned"))?;
        Ok(f(&mut conn)?)
    }

    /// Tests only: the bridge queues through `Bridge::queue_prompt`, which is `enqueue_with_files`.
    #[cfg(test)]
    /// Store a prompt for `session` (once per Telegram update) and report its place in that session's queue.
    pub fn enqueue(
        &self,
        update_id: i64,
        chat_id: i64,
        tg_message_id: i64,
        text: &str,
        session_id: &str,
        user_id: i64,
    ) -> Result<Enqueued> {
        self.enqueue_with_files(update_id, chat_id, tg_message_id, text, session_id, user_id, &[], &[])
    }

    /// [`Self::enqueue`] with files, stored in the same transaction as the prompt. `parts` are the update IDs
    /// of the media parts the prompt was built from; they are marked done in that transaction too.
    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_with_files(
        &self,
        update_id: i64,
        chat_id: i64,
        tg_message_id: i64,
        text: &str,
        session_id: &str,
        user_id: i64,
        files: &[Attachment],
        parts: &[i64],
    ) -> Result<Enqueued> {
        self.with(|conn| {
            let tx = conn.transaction()?;
            let now = now_ms();
            let oc_message_id = format!("msg_telegram_{now}_{update_id}");
            let inserted = tx.execute(
                "INSERT OR IGNORE INTO prompts
                   (update_id, chat_id, tg_message_id, text, oc_message_id, session_id, user_id, state, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?7, ?8, 'queued', ?6, ?6)",
                params![update_id, chat_id, tg_message_id, text, oc_message_id, now, session_id, user_id],
            )?;
            let prompt = tx.query_row(
                &format!("SELECT {COLUMNS} FROM prompts WHERE update_id = ?1"),
                [update_id],
                row_to_prompt,
            )?;
            if inserted == 1 {
                for (i, f) in files.iter().enumerate() {
                    tx.execute(
                        "INSERT INTO attachments (prompt_id, idx, name, mime, data) VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![prompt.id, i as i64, f.name, f.mime, f.data],
                    )?;
                }
            }
            for id in parts {
                tx.execute("UPDATE media_parts SET done = 1 WHERE update_id = ?1", [id])?;
            }
            let ahead: i64 = tx.query_row(
                "SELECT COUNT(*) FROM prompts WHERE state IN ('queued','active') AND id < ?1 AND session_id IS ?2",
                params![prompt.id, prompt.session_id],
                |r| r.get(0),
            )?;
            tx.commit()?;
            Ok(Enqueued {
                prompt,
                ahead: ahead as u64,
                duplicate: inserted == 0,
            })
        })
    }

    /// A prompt's files in order: empty when it has none, `None` when they were already deleted.
    pub fn attachments(&self, prompt_id: i64) -> Result<Option<Vec<Attachment>>> {
        let rows: Vec<(String, String, Option<Vec<u8>>)> = self.with(|conn| {
            let mut stmt =
                conn.prepare("SELECT name, mime, data FROM attachments WHERE prompt_id = ?1 ORDER BY idx")?;
            stmt.query_map([prompt_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect()
        })?;
        let mut out = Vec::new();
        for (name, mime, data) in rows {
            let (Some(data), Some(mime)) = (data, crate::attachments::stored_mime(&mime)) else {
                return Ok(None);
            };
            out.push(Attachment { name, mime, data });
        }
        Ok(Some(out))
    }

    /// Keep a photo or file message until its group is built (once per Telegram update).
    /// Pushes back the group's `ready_at`, so every part waits for the newest one.
    pub fn stash_media(&self, part: &MediaPart) -> Result<()> {
        self.with(|conn| {
            let tx = conn.transaction()?;
            tx.execute(
                "INSERT OR IGNORE INTO media_parts
                   (update_id, group_key, chat_id, user_id, tg_message_id, reply_to, text, file, ready_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    part.update_id,
                    part.group_key,
                    part.chat_id,
                    part.user_id,
                    part.tg_message_id,
                    part.reply_to,
                    part.text,
                    part.file,
                    part.ready_at
                ],
            )?;
            tx.execute(
                "UPDATE media_parts SET ready_at = MAX(ready_at, ?2) WHERE group_key = ?1 AND done = 0",
                params![part.group_key, part.ready_at],
            )?;
            tx.commit()
        })
    }

    /// Groups of media parts whose wait is over (all of them with `all`), each in arrival order.
    pub fn ready_media(&self, now: i64, all: bool) -> Result<Vec<Vec<MediaPart>>> {
        let parts: Vec<MediaPart> = self.with(|conn| {
            let mut stmt = conn.prepare(
                "SELECT update_id, group_key, chat_id, user_id, tg_message_id, reply_to, text, file, ready_at
                   FROM media_parts WHERE done = 0 ORDER BY update_id",
            )?;
            stmt.query_map([], |r| {
                Ok(MediaPart {
                    update_id: r.get(0)?,
                    group_key: r.get(1)?,
                    chat_id: r.get(2)?,
                    user_id: r.get(3)?,
                    tg_message_id: r.get(4)?,
                    reply_to: r.get(5)?,
                    text: r.get(6)?,
                    file: r.get(7)?,
                    ready_at: r.get(8)?,
                })
            })?
            .collect()
        })?;
        let mut groups: Vec<Vec<MediaPart>> = Vec::new();
        for p in parts {
            match groups.iter_mut().find(|g| g[0].group_key == p.group_key) {
                Some(g) => g.push(p),
                None => groups.push(vec![p]),
            }
        }
        groups.retain(|g| all || g.iter().all(|p| p.ready_at <= now));
        Ok(groups)
    }

    /// Mark media parts handled without a prompt (refused, or not meant for the bot).
    pub fn finish_media(&self, parts: &[i64]) -> Result<()> {
        self.with(|conn| {
            let tx = conn.transaction()?;
            for id in parts {
                tx.execute("UPDATE media_parts SET done = 1 WHERE update_id = ?1", [id])?;
            }
            tx.commit()
        })
    }

    /// Whether a handled part of this group was meant for the bot (a late album part then is too).
    pub fn media_group_was_meant(&self, group: &str) -> Result<bool> {
        self.with(|conn| {
            conn.prepare("SELECT 1 FROM media_parts WHERE group_key = ?1 AND done = 1 AND text IS NOT NULL")?
                .exists([group])
        })
    }

    /// Delete the files of prompts that ended before `cutoff` (ms), and handled media parts. Their names
    /// stay, so `/retry` can say the files are gone.
    pub fn prune_files(&self, cutoff: i64) -> Result<()> {
        self.with(|conn| {
            conn.execute(
                "UPDATE attachments SET data = NULL WHERE data IS NOT NULL AND prompt_id IN
                   (SELECT id FROM prompts WHERE state IN ('done','failed','cancelled') AND updated_at < ?1)",
                [cutoff],
            )?;
            conn.execute("DELETE FROM media_parts WHERE done = 1 AND ready_at < ?1", [cutoff])
                .map(|_| ())
        })
    }

    /// The next prompt of each session with work: its active one (left from before a restart), else its
    /// oldest queued one. Active ones come first, then by age.
    pub fn runnable(&self) -> Result<Vec<Prompt>> {
        let mut seen = std::collections::HashSet::new();
        Ok(self
            .pending()?
            .into_iter()
            .filter(|p| seen.insert(p.session_id.clone()))
            .collect())
    }

    /// Give prompts queued by an older version (no session) to `session`.
    pub fn bind_unbound(&self, session_id: &str) -> Result<()> {
        self.with(|conn| {
            conn.execute(
                "UPDATE prompts SET session_id = ?1 WHERE session_id IS NULL AND state IN ('queued','active')",
                [session_id],
            )
            .map(|_| ())
        })
    }

    /// Remember that a bot message in `chat` belongs to `session`, so a reply to it continues that session.
    pub fn record_replies(&self, chat_id: i64, message_ids: &[i64], session_id: &str, user_id: i64) -> Result<()> {
        self.with(|conn| {
            let tx = conn.transaction()?;
            for id in message_ids {
                tx.execute(
                    "INSERT OR REPLACE INTO replies (chat_id, message_id, session_id, user_id, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![chat_id, id, session_id, user_id, now_ms()],
                )?;
            }
            tx.commit()
        })
    }

    /// The session a bot message belongs to, if it was recorded for this user (`owner` also
    /// matches rows from before multiple users).
    pub fn reply_session(&self, chat_id: i64, message_id: i64, user_id: i64, owner: bool) -> Result<Option<String>> {
        self.with(|conn| {
            conn.query_row(
                "SELECT session_id FROM replies WHERE chat_id = ?1 AND message_id = ?2
                   AND (user_id = ?3 OR (user_id IS NULL AND ?4))",
                params![chat_id, message_id, user_id, owner],
                |r| r.get(0),
            )
            .optional()
        })
    }

    #[cfg(test)]
    pub fn next(&self) -> Result<Option<Prompt>> {
        self.with(|conn| {
            conn.query_row(
                &format!(
                    "SELECT {COLUMNS} FROM prompts WHERE state IN ('active','queued')
                     ORDER BY CASE state WHEN 'active' THEN 0 ELSE 1 END, id LIMIT 1"
                ),
                [],
                row_to_prompt,
            )
            .optional()
        })
    }

    #[cfg(test)]
    pub fn active(&self) -> Result<Option<Prompt>> {
        self.with(|conn| {
            conn.query_row(
                &format!("SELECT {COLUMNS} FROM prompts WHERE state = 'active' ORDER BY id LIMIT 1"),
                [],
                row_to_prompt,
            )
            .optional()
        })
    }

    pub fn mark_active(&self, id: i64, session_id: &str) -> Result<()> {
        self.with(|conn| {
            conn.execute(
                "UPDATE prompts SET state = 'active', session_id = ?2, updated_at = ?3 WHERE id = ?1",
                params![id, session_id, now_ms()],
            )
            .map(|_| ())
        })
    }

    pub fn mark_submitted(&self, id: i64) -> Result<()> {
        self.with(|conn| {
            conn.execute(
                "UPDATE prompts SET submitted = 1, updated_at = ?2 WHERE id = ?1",
                params![id, now_ms()],
            )
            .map(|_| ())
        })
    }

    pub fn finish(&self, id: i64, state: State, error: Option<&str>) -> Result<()> {
        self.with(|conn| {
            conn.execute(
                "UPDATE prompts SET state = ?2, error = ?3, updated_at = ?4 WHERE id = ?1",
                params![id, state.as_str(), error, now_ms()],
            )
            .map(|_| ())
        })
    }

    pub fn counts(&self) -> Result<Counts> {
        self.with(|conn| {
            let active: i64 =
                conn.query_row("SELECT COUNT(*) FROM prompts WHERE state = 'active'", [], |r| r.get(0))?;
            let waiting: i64 =
                conn.query_row("SELECT COUNT(*) FROM prompts WHERE state = 'queued'", [], |r| r.get(0))?;
            Ok(Counts {
                active: active > 0,
                waiting: waiting as u64,
            })
        })
    }

    pub fn get(&self, key: &str) -> Result<Option<String>> {
        self.with(|conn| {
            conn.query_row("SELECT value FROM kv WHERE key = ?1", [key], |r| r.get(0))
                .optional()
        })
    }

    pub fn set(&self, key: &str, value: &str) -> Result<()> {
        self.with(|conn| {
            conn.execute(
                "INSERT INTO kv (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )
            .map(|_| ())
        })
    }

    /// Set `key` only if it is not set yet; true for the one caller that set it. Atomic, so two taps can't both win.
    pub fn claim(&self, key: &str) -> Result<bool> {
        self.with(|conn| {
            conn.execute("INSERT OR IGNORE INTO kv (key, value) VALUES (?1, '1')", params![key])
                .map(|n| n == 1)
        })
    }

    /// Prompts not yet finished: the active one first, then the queue in order.
    pub fn pending(&self) -> Result<Vec<Prompt>> {
        self.with(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {COLUMNS} FROM prompts WHERE state IN ('active','queued')
                 ORDER BY CASE state WHEN 'active' THEN 0 ELSE 1 END, id"
            ))?;
            stmt.query_map([], row_to_prompt)?.collect()
        })
    }

    /// Save a schedule and return its ID.
    pub fn add_schedule(&self, s: &NewSchedule<'_>) -> Result<i64> {
        self.with(|conn| {
            conn.execute(
                "INSERT INTO schedules (user_id, chat_id, tg_message_id, dir, kind, interval_secs, prompt, next_run, created_at)
                 VALUES (?1, ?2, ?3, ?9, ?4, ?5, ?6, ?7, ?8)",
                params![s.user_id, s.chat_id, s.tg_message_id, s.kind, s.interval_secs, s.prompt, s.next_run, now_ms(), s.dir],
            )?;
            Ok(conn.last_insert_rowid())
        })
    }

    pub fn schedules(&self, user_id: i64) -> Result<Vec<Schedule>> {
        self.with(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {SCHEDULE_COLUMNS} FROM schedules WHERE user_id = ?1 ORDER BY id"
            ))?;
            stmt.query_map([user_id], row_to_schedule)?.collect()
        })
    }

    pub fn due_schedules(&self, now: i64) -> Result<Vec<Schedule>> {
        self.with(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {SCHEDULE_COLUMNS} FROM schedules WHERE next_run <= ?1 ORDER BY next_run, id"
            ))?;
            stmt.query_map([now], row_to_schedule)?.collect()
        })
    }

    /// A run was queued: count it and set the next one, or drop a one-shot schedule (`next_run` none).
    pub fn schedule_ran(&self, id: i64, next_run: Option<i64>) -> Result<()> {
        self.with(|conn| match next_run {
            Some(n) => conn
                .execute(
                    "UPDATE schedules SET runs = runs + 1, next_run = ?2 WHERE id = ?1",
                    params![id, n],
                )
                .map(|_| ()),
            None => conn.execute("DELETE FROM schedules WHERE id = ?1", [id]).map(|_| ()),
        })
    }

    /// Remove one of `user_id`'s schedules; false if it isn't theirs or doesn't exist.
    pub fn remove_schedule(&self, id: i64, user_id: i64) -> Result<bool> {
        self.with(|conn| {
            conn.execute(
                "DELETE FROM schedules WHERE id = ?1 AND user_id = ?2",
                params![id, user_id],
            )
            .map(|n| n == 1)
        })
    }

    /// Prompts that ended (done or failed) since `since_ms`: (user, scheduled run?, failed?, error), oldest first.
    pub fn finished_since(&self, since_ms: i64) -> Result<Vec<Finished>> {
        self.with(|conn| {
            let mut stmt = conn.prepare(
                "SELECT user_id, update_id < 0, state = 'failed', COALESCE(error, '') FROM prompts
                 WHERE state IN ('done','failed') AND updated_at >= ?1 ORDER BY id",
            )?;
            stmt.query_map([since_ms], |r| {
                Ok(Finished {
                    user_id: r.get(0)?,
                    scheduled: r.get(1)?,
                    failed: r.get(2)?,
                    error: r.get(3)?,
                })
            })?
            .collect()
        })
    }

    /// The newest failed prompts with their error text, for the dashboard.
    pub fn recent_failures(&self, limit: usize) -> Result<Vec<Failure>> {
        self.with(|conn| {
            let mut stmt = conn.prepare(
                "SELECT user_id, COALESCE(error, 'failed'), updated_at FROM prompts
                 WHERE state = 'failed' ORDER BY id DESC LIMIT ?1",
            )?;
            stmt.query_map([limit as i64], |r| {
                Ok(Failure {
                    user_id: r.get(0)?,
                    error: r.get(1)?,
                    at_ms: r.get(2)?,
                })
            })?
            .collect()
        })
    }

    /// Cancel a prompt only while it is still queued. Returns false if it already started or finished.
    pub fn cancel_queued(&self, id: i64) -> Result<bool> {
        self.with(|conn| {
            conn.execute(
                "UPDATE prompts SET state = 'cancelled', updated_at = ?2 WHERE id = ?1 AND state = 'queued'",
                params![id, now_ms()],
            )
            .map(|n| n == 1)
        })
    }

    /// Cancel every prompt of `session` that hasn't started yet; returns how many. For closing a session.
    pub fn cancel_queued_for(&self, session: &str) -> Result<usize> {
        self.with(|conn| {
            conn.execute(
                "UPDATE prompts SET state = 'cancelled', updated_at = ?2 WHERE session_id = ?1 AND state = 'queued'",
                params![session, now_ms()],
            )
        })
    }

    /// Forget which bot messages belong to `session`, so a reply to one of them can't continue a closed session.
    pub fn forget_replies(&self, session: &str) -> Result<()> {
        self.with(|conn| {
            conn.execute("DELETE FROM replies WHERE session_id = ?1", [session])
                .map(|_| ())
        })
    }

    /// This user's most recent prompt that ran to an end (done or failed).
    pub fn last_finished(&self, user_id: i64, owner: bool) -> Result<Option<Prompt>> {
        self.with(|conn| {
            conn.query_row(
                &format!(
                    "SELECT {COLUMNS} FROM prompts WHERE state IN ('done','failed')
                       AND (user_id = ?1 OR (user_id IS NULL AND ?2)) ORDER BY id DESC LIMIT 1"
                ),
                params![user_id, owner],
                row_to_prompt,
            )
            .optional()
        })
    }

    /// The newest prompts of `session` that ran to an end (done or failed), newest first.
    pub fn finished_in(&self, session: &str, limit: usize) -> Result<Vec<Prompt>> {
        self.with(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {COLUMNS} FROM prompts WHERE state IN ('done','failed') AND session_id = ?1
                 ORDER BY id DESC LIMIT ?2"
            ))?;
            stmt.query_map(params![session, limit as i64], row_to_prompt)?.collect()
        })
    }

    /// How many prompts of other sessions were queued, started or finished at or after `since_ms`.
    pub fn other_prompts_since(&self, session: &str, since_ms: i64) -> Result<usize> {
        self.with(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM prompts WHERE session_id IS NOT NULL AND session_id != ?1 AND updated_at >= ?2",
                params![session, since_ms],
                |r| r.get::<_, i64>(0),
            )
            .map(|n| n as usize)
        })
    }

    pub fn delete(&self, key: &str) -> Result<()> {
        self.with(|conn| conn.execute("DELETE FROM kv WHERE key = ?1", [key]).map(|_| ()))
    }
}

const SCHEDULE_COLUMNS: &str =
    "id, user_id, chat_id, tg_message_id, dir, kind, interval_secs, prompt, next_run, runs, created_at";

fn row_to_schedule(r: &rusqlite::Row<'_>) -> rusqlite::Result<Schedule> {
    Ok(Schedule {
        id: r.get(0)?,
        user_id: r.get(1)?,
        chat_id: r.get(2)?,
        tg_message_id: r.get(3)?,
        dir: r.get(4)?,
        kind: r.get(5)?,
        interval_secs: r.get(6)?,
        prompt: r.get(7)?,
        next_run: r.get(8)?,
        runs: r.get(9)?,
        created_at: r.get(10)?,
    })
}

const COLUMNS: &str =
    "id, update_id, chat_id, tg_message_id, text, oc_message_id, session_id, state, submitted, user_id";

fn row_to_prompt(r: &rusqlite::Row<'_>) -> rusqlite::Result<Prompt> {
    Ok(Prompt {
        id: r.get(0)?,
        update_id: r.get(1)?,
        chat_id: r.get(2)?,
        tg_message_id: r.get(3)?,
        text: r.get(4)?,
        oc_message_id: r.get(5)?,
        session_id: r.get(6)?,
        state: State::parse(&r.get::<_, String>(7)?),
        submitted: r.get::<_, i64>(8)? != 0,
        user_id: r.get(9)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enqueue_reports_position_and_dedups_updates() {
        let s = Store::open_in_memory().unwrap();
        let a = s.enqueue(10, 1, 100, "first", "ses_x", 1).unwrap();
        let b = s.enqueue(11, 1, 101, "second", "ses_x", 1).unwrap();
        let c = s.enqueue(12, 1, 102, "third", "ses_x", 1).unwrap();
        assert_eq!((a.ahead, b.ahead, c.ahead), (0, 1, 2));
        assert!(!a.duplicate);
        assert!(a.prompt.oc_message_id.starts_with("msg_"));
        assert_ne!(a.prompt.oc_message_id, b.prompt.oc_message_id);

        let again = s.enqueue(11, 1, 101, "second", "ses_x", 1).unwrap();
        assert!(again.duplicate);
        assert_eq!(again.prompt.id, b.prompt.id);
        assert_eq!(
            again.prompt.oc_message_id, b.prompt.oc_message_id,
            "message ID is stable across retries"
        );
        assert_eq!(
            s.counts().unwrap(),
            Counts {
                active: false,
                waiting: 3
            }
        );
    }

    #[test]
    fn next_prefers_active_then_arrival_order() {
        let s = Store::open_in_memory().unwrap();
        let a = s.enqueue(1, 1, 1, "a", "ses_x", 1).unwrap().prompt;
        let b = s.enqueue(2, 1, 2, "b", "ses_x", 1).unwrap().prompt;
        assert_eq!(s.next().unwrap().unwrap().id, a.id);
        s.mark_active(b.id, "ses_x").unwrap();
        assert_eq!(s.next().unwrap().unwrap().id, b.id, "an active prompt is resumed first");
        s.finish(b.id, State::Done, None).unwrap();
        assert_eq!(s.next().unwrap().unwrap().id, a.id);
        s.mark_active(a.id, "ses_x").unwrap();
        s.mark_submitted(a.id).unwrap();
        let active = s.active().unwrap().unwrap();
        assert!(active.submitted);
        assert_eq!(active.session_id.as_deref(), Some("ses_x"));
        assert_eq!(
            s.counts().unwrap(),
            Counts {
                active: true,
                waiting: 0
            }
        );
        s.finish(a.id, State::Failed, Some("boom")).unwrap();
        assert_eq!(s.next().unwrap(), None);
    }

    #[test]
    fn state_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/queue.sqlite3");
        {
            let s = Store::open(&path).unwrap();
            let p = s.enqueue(5, 1, 1, "persist me", "ses_x", 1).unwrap().prompt;
            s.mark_active(p.id, "ses_1").unwrap();
            s.mark_submitted(p.id).unwrap();
            s.enqueue(6, 1, 2, "later", "ses_x", 1).unwrap();
            s.set(KEY_SESSION, "ses_1").unwrap();
            s.set(KEY_OFFSET, "7").unwrap();
        }
        let s = Store::open(&path).unwrap();
        let p = s.next().unwrap().unwrap();
        assert_eq!(p.text, "persist me");
        assert!(p.submitted);
        assert_eq!(s.get(KEY_SESSION).unwrap().as_deref(), Some("ses_1"));
        assert_eq!(s.get(KEY_OFFSET).unwrap().as_deref(), Some("7"));
        assert_eq!(
            s.counts().unwrap(),
            Counts {
                active: true,
                waiting: 1
            }
        );
    }

    #[test]
    fn pending_cancel_and_last_finished() {
        let s = Store::open_in_memory().unwrap();
        let a = s.enqueue(1, 1, 1, "a", "ses_x", 1).unwrap().prompt;
        let b = s.enqueue(2, 1, 2, "b", "ses_x", 1).unwrap().prompt;
        let c = s.enqueue(3, 1, 3, "c", "ses_x", 1).unwrap().prompt;
        s.mark_active(a.id, "ses").unwrap();
        let ids: Vec<_> = s.pending().unwrap().iter().map(|p| p.id).collect();
        assert_eq!(ids, [a.id, b.id, c.id]);
        assert!(!s.cancel_queued(a.id).unwrap(), "active prompts can't be cancelled");
        assert!(s.cancel_queued(b.id).unwrap());
        assert!(!s.cancel_queued(b.id).unwrap());
        assert_eq!(s.next().unwrap().unwrap().id, a.id);
        assert_eq!(
            s.counts().unwrap(),
            Counts {
                active: true,
                waiting: 1
            }
        );
        assert_eq!(s.last_finished(1, true).unwrap(), None, "cancelled prompts don't count");
        s.finish(a.id, State::Failed, Some("x")).unwrap();
        assert_eq!(s.last_finished(1, true).unwrap().unwrap().text, "a");
        s.finish(c.id, State::Done, None).unwrap();
        s.set("k", "v").unwrap();
        assert_eq!(s.get("k").unwrap().as_deref(), Some("v"));
        s.delete("k").unwrap();
        assert_eq!(s.get("k").unwrap(), None);
    }

    #[test]
    fn each_session_runs_in_order_and_replies_route_back() {
        let s = Store::open_in_memory().unwrap();
        let a1 = s.enqueue(1, 1, 1, "a1", "ses_a", 1).unwrap();
        let b1 = s.enqueue(2, 1, 2, "b1", "ses_b", 1).unwrap();
        let a2 = s.enqueue(3, 1, 3, "a2", "ses_a", 1).unwrap();
        assert_eq!(
            (a1.ahead, b1.ahead, a2.ahead),
            (0, 0, 1),
            "places count within a session"
        );
        let next: Vec<_> = s.runnable().unwrap().iter().map(|p| p.text.clone()).collect();
        assert_eq!(next, ["a1", "b1"], "one prompt per session, oldest first");
        s.mark_active(b1.prompt.id, "ses_b").unwrap();
        let next: Vec<_> = s.runnable().unwrap().iter().map(|p| p.text.clone()).collect();
        assert_eq!(next, ["b1", "a1"], "an active prompt is resumed first");
        s.finish(a1.prompt.id, State::Done, None).unwrap();
        assert_eq!(s.runnable().unwrap()[1].text, "a2");

        s.record_replies(-5, &[10, 11], "ses_b", 1).unwrap();
        assert_eq!(s.reply_session(-5, 11, 1, true).unwrap().as_deref(), Some("ses_b"));
        assert_eq!(s.reply_session(-5, 12, 1, true).unwrap(), None);
        assert_eq!(
            s.reply_session(7, 10, 1, true).unwrap(),
            None,
            "message IDs are per chat"
        );
        assert_eq!(
            s.reply_session(-5, 11, 2, false).unwrap(),
            None,
            "another user can't continue it"
        );
    }
}
