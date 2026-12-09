//! The persistent prompt queue (SQLite).
//!
//! Every prompt is written here before the user gets an acknowledgement, so a
//! crash or restart never loses one. Each row carries the OpenCode message ID it
//! will be (or was) submitted with, which makes resubmission idempotent.

use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prompt {
    pub id: i64,
    pub update_id: i64,
    pub chat_id: i64,
    pub tg_message_id: i64,
    pub text: String,
    /// The OpenCode message ID used for submission (`msg_...`).
    pub oc_message_id: String,
    /// The session the prompt was submitted to, once it became active.
    pub session_id: Option<String>,
    pub state: State,
    /// True once OpenCode accepted the prompt.
    pub submitted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Enqueued {
    pub prompt: Prompt,
    /// Prompts (active or queued) ahead of this one.
    pub ahead: u64,
    /// True when this Telegram update was already stored earlier.
    pub duplicate: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    pub active: bool,
    pub waiting: u64,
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

fn now_ms() -> i64 {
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
        Self::init(conn)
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

    /// Store a prompt (once per Telegram update) and report its place in the queue.
    pub fn enqueue(&self, update_id: i64, chat_id: i64, tg_message_id: i64, text: &str) -> Result<Enqueued> {
        self.with(|conn| {
            let tx = conn.transaction()?;
            let now = now_ms();
            let oc_message_id = format!("msg_telegram_{now}_{update_id}");
            let inserted = tx.execute(
                "INSERT OR IGNORE INTO prompts
                   (update_id, chat_id, tg_message_id, text, oc_message_id, state, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'queued', ?6, ?6)",
                params![update_id, chat_id, tg_message_id, text, oc_message_id, now],
            )?;
            let prompt = tx.query_row(
                &format!("SELECT {COLUMNS} FROM prompts WHERE update_id = ?1"),
                [update_id],
                row_to_prompt,
            )?;
            let ahead: i64 = tx.query_row(
                "SELECT COUNT(*) FROM prompts WHERE state IN ('queued','active') AND id < ?1",
                [prompt.id],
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

    /// The prompt to work on next: an active one left from before a restart, else the oldest queued.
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

    /// The most recent prompt that ran to an end (done or failed).
    pub fn last_finished(&self) -> Result<Option<Prompt>> {
        self.with(|conn| {
            conn.query_row(
                &format!("SELECT {COLUMNS} FROM prompts WHERE state IN ('done','failed') ORDER BY id DESC LIMIT 1"),
                [],
                row_to_prompt,
            )
            .optional()
        })
    }

    /// Set several keys only if nothing is active or queued, atomically with that check.
    pub fn set_if_idle(&self, pairs: &[(&str, &str)]) -> Result<bool> {
        self.with(|conn| {
            let tx = conn.transaction()?;
            let busy: i64 = tx.query_row(
                "SELECT COUNT(*) FROM prompts WHERE state IN ('queued','active')",
                [],
                |r| r.get(0),
            )?;
            if busy > 0 {
                return Ok(false);
            }
            for (k, v) in pairs {
                tx.execute(
                    "INSERT INTO kv (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    params![k, v],
                )?;
            }
            tx.commit()?;
            Ok(true)
        })
    }

    pub fn delete(&self, key: &str) -> Result<()> {
        self.with(|conn| conn.execute("DELETE FROM kv WHERE key = ?1", [key]).map(|_| ()))
    }
}

const COLUMNS: &str = "id, update_id, chat_id, tg_message_id, text, oc_message_id, session_id, state, submitted";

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
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enqueue_reports_position_and_dedups_updates() {
        let s = Store::open_in_memory().unwrap();
        let a = s.enqueue(10, 1, 100, "first").unwrap();
        let b = s.enqueue(11, 1, 101, "second").unwrap();
        let c = s.enqueue(12, 1, 102, "third").unwrap();
        assert_eq!((a.ahead, b.ahead, c.ahead), (0, 1, 2));
        assert!(!a.duplicate);
        assert!(a.prompt.oc_message_id.starts_with("msg_"));
        assert_ne!(a.prompt.oc_message_id, b.prompt.oc_message_id);

        let again = s.enqueue(11, 1, 101, "second").unwrap();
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
        let a = s.enqueue(1, 1, 1, "a").unwrap().prompt;
        let b = s.enqueue(2, 1, 2, "b").unwrap().prompt;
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
            let p = s.enqueue(5, 1, 1, "persist me").unwrap().prompt;
            s.mark_active(p.id, "ses_1").unwrap();
            s.mark_submitted(p.id).unwrap();
            s.enqueue(6, 1, 2, "later").unwrap();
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
        let a = s.enqueue(1, 1, 1, "a").unwrap().prompt;
        let b = s.enqueue(2, 1, 2, "b").unwrap().prompt;
        let c = s.enqueue(3, 1, 3, "c").unwrap().prompt;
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
        assert_eq!(s.last_finished().unwrap(), None, "cancelled prompts don't count");
        s.finish(a.id, State::Failed, Some("x")).unwrap();
        assert_eq!(s.last_finished().unwrap().unwrap().text, "a");
        assert!(!s.set_if_idle(&[("k", "v")]).unwrap(), "c is still queued");
        s.finish(c.id, State::Done, None).unwrap();
        assert!(s.set_if_idle(&[("k", "v"), ("k2", "v2")]).unwrap());
        assert_eq!(s.get("k2").unwrap().as_deref(), Some("v2"));
        s.delete("k").unwrap();
        assert_eq!(s.get("k").unwrap(), None);
    }
}
