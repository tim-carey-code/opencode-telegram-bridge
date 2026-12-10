//! A read-only view of the bridge: what the `watch` dashboard shows.
//!
//! Everything here only reads. The SQLite queue is opened with `SQLITE_OPEN_READ_ONLY` (and `query_only`), so it
//! can never create, migrate or change the database, and OpenCode is reached only through `GET` calls. Message
//! text is cut to a short single-line preview, and any secret the caller hands in is scrubbed from every string
//! before it leaves this module. Another front end (such as a Telegram `/dashboard`) can reuse [`Snapshot::collect`].

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};

use crate::config::{Config, Guest};
use crate::opencode::Backends;
use crate::store::{KEY_EFFORT, KEY_MODEL};

/// Longest message preview, in characters.
pub const PREVIEW_CHARS: usize = 40;
/// Longest error text, in characters.
pub const ERROR_CHARS: usize = 120;
/// How many sessions get a detail lookup (model and agent) per refresh.
const MAX_SESSION_DETAILS: usize = 12;
const MAX_ERRORS: usize = 8;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Snapshot {
    pub taken_at_ms: i64,
    pub users: Vec<UserRow>,
    pub sessions: Vec<SessionRow>,
    pub turns: Vec<TurnRow>,
    pub errors: Vec<ErrorRow>,
    /// Why the queue database could not be read, if it could not.
    pub db_problem: Option<String>,
    /// Why OpenCode could not be read, if it could not.
    pub opencode_problem: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UserRow {
    pub id: i64,
    pub name: String,
    pub role: &'static str,
    pub project: String,
    /// The `/model` and `/effort` the person chose, if any.
    pub model: Option<String>,
    pub effort: Option<String>,
    pub queued: u64,
    pub active: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionRow {
    pub id: String,
    pub user: String,
    pub project: String,
    pub title: String,
    /// `plan` or `build` (or whatever agent the session reports).
    pub mode: String,
    pub model: String,
    pub running: bool,
    pub updated_ms: i64,
    pub queued: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TurnRow {
    pub user: String,
    pub session: String,
    pub preview: String,
    pub age_secs: i64,
    pub behind: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ErrorRow {
    pub user: String,
    pub session: String,
    pub preview: String,
    pub error: String,
    pub age_secs: i64,
}

/// One line, control characters and whitespace runs collapsed, at most `max` characters, secrets scrubbed.
pub fn clean(text: &str, max: usize, secrets: &[String]) -> String {
    let mut text = text.to_string();
    for s in secrets.iter().filter(|s| s.len() >= 4) {
        text = text.replace(s.as_str(), "***");
    }
    let one: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let one: String = one.chars().filter(|c| !c.is_control()).collect();
    if one.chars().count() <= max {
        one
    } else {
        let cut: String = one.chars().take(max.saturating_sub(1)).collect();
        format!("{}…", cut.trim_end())
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn short(id: &str) -> String {
    let tail: String = id.chars().rev().take(6).collect::<Vec<_>>().into_iter().rev().collect();
    format!("…{tail}")
}

/// The queue database, opened so that nothing can be written.
pub struct ReadOnlyDb {
    conn: Connection,
    has_user_id: bool,
}

#[derive(Debug)]
struct PromptRow {
    user: Option<i64>,
    session: Option<String>,
    text: String,
    error: Option<String>,
    state: String,
    updated_ms: i64,
}

impl ReadOnlyDb {
    pub fn open(path: &Path) -> Result<Self> {
        let conn =
            Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
                .with_context(|| format!("cannot open {} read-only (has the bridge run yet?)", path.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(2))?;
        conn.pragma_update(None, "query_only", true)?;
        let has_user_id = conn
            .prepare("SELECT 1 FROM pragma_table_info('prompts') WHERE name = 'user_id'")?
            .exists([])?;
        Ok(Self { conn, has_user_id })
    }

    fn kv(&self, key: &str) -> Option<String> {
        self.conn
            .query_row("SELECT value FROM kv WHERE key = ?1", [key], |r| r.get(0))
            .ok()
    }

    fn prompts(&self, states: &[&str], limit: i64) -> Result<Vec<PromptRow>> {
        let user = if self.has_user_id { "user_id" } else { "NULL" };
        let marks = vec!["?"; states.len()].join(",");
        let sql = format!(
            "SELECT {user}, session_id, text, error, state, updated_at FROM prompts \
             WHERE state IN ({marks}) ORDER BY id DESC LIMIT {limit}"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(states.iter()), |r| {
            Ok(PromptRow {
                user: r.get(0)?,
                session: r.get(1)?,
                text: r.get(2)?,
                error: r.get(3)?,
                state: r.get(4)?,
                updated_ms: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

struct Person {
    id: i64,
    name: String,
    role: &'static str,
    project: String,
    guest: Option<Guest>,
}

fn people(cfg: &Config) -> Vec<Person> {
    let owner_project = cfg
        .opencode
        .projects
        .first()
        .map(|(n, _)| n.clone())
        .unwrap_or_default();
    let mut v = vec![Person {
        id: cfg.telegram.allowed_user_id,
        name: "owner".into(),
        role: "owner",
        project: owner_project,
        guest: None,
    }];
    for g in &cfg.telegram.guests {
        v.push(Person {
            id: g.id,
            name: g.name.clone(),
            role: "admin",
            project: g.project.0.clone(),
            guest: Some(g.clone()),
        });
    }
    v
}

impl Snapshot {
    /// Read the queue database and OpenCode. Failures of either half are reported in the snapshot, not raised.
    pub async fn collect(cfg: &Config, db: &ReadOnlyDb, backends: &Backends, secrets: &[String]) -> Snapshot {
        let now = now_ms();
        let mut snap = Snapshot {
            taken_at_ms: now,
            ..Default::default()
        };
        let people = people(cfg);
        let owner_id = cfg.telegram.allowed_user_id;
        let name_of = |id: Option<i64>| -> String {
            let id = id.unwrap_or(owner_id);
            people
                .iter()
                .find(|p| p.id == id)
                .map_or_else(|| format!("user {id}"), |p| p.name.clone())
        };

        // Queue database.
        let mut queued: HashMap<i64, u64> = HashMap::new();
        let mut active: HashMap<i64, u64> = HashMap::new();
        let mut per_session: HashMap<String, u64> = HashMap::new();
        let mut active_rows = Vec::new();
        match db.prompts(&["queued", "active"], 500) {
            Ok(rows) => {
                for r in rows.into_iter().rev() {
                    let uid = r.user.unwrap_or(owner_id);
                    if r.state == "active" {
                        *active.entry(uid).or_default() += 1;
                    } else {
                        *queued.entry(uid).or_default() += 1;
                    }
                    if let Some(s) = &r.session {
                        *per_session.entry(s.clone()).or_default() += 1;
                    }
                    if r.state == "active" {
                        active_rows.push(r);
                    }
                }
            }
            Err(e) => snap.db_problem = Some(clean(&format!("{e:#}"), ERROR_CHARS, secrets)),
        }
        match db.prompts(&["failed"], 50) {
            Ok(rows) => {
                snap.errors = rows
                    .iter()
                    .filter(|r| r.error.is_some())
                    .take(MAX_ERRORS)
                    .map(|r| ErrorRow {
                        user: name_of(r.user),
                        session: r.session.as_deref().map(short).unwrap_or_default(),
                        preview: clean(&r.text, PREVIEW_CHARS, secrets),
                        error: clean(r.error.as_deref().unwrap_or(""), ERROR_CHARS, secrets),
                        age_secs: ((now - r.updated_ms) / 1000).max(0),
                    })
                    .collect();
            }
            Err(e) => snap.db_problem = Some(clean(&format!("{e:#}"), ERROR_CHARS, secrets)),
        }

        // OpenCode: the bridge's sessions in every project somebody can use: the owner's projects in the owner's
        // OpenCode, and each admin's project in their own (whose sessions are theirs, whatever it reports).
        let mut places: Vec<(String, String, Option<i64>)> = cfg
            .opencode
            .projects
            .iter()
            .map(|(n, d)| (n.clone(), d.to_string_lossy().into_owned(), None))
            .collect();
        places.dedup();
        for g in &cfg.telegram.guests {
            places.push((
                g.project.0.clone(),
                g.project.1.to_string_lossy().into_owned(),
                Some(g.id),
            ));
        }
        let mut running: HashSet<String> = HashSet::new();
        let mut found = Vec::new();
        let mut problems: Vec<String> = Vec::new();
        let mut down: HashSet<Option<i64>> = HashSet::new();
        for (project, dir, guest) in &places {
            if down.contains(guest) {
                continue;
            }
            let oc = backends.of_user(*guest);
            let who = guest.map_or_else(|| "owner".to_string(), |g| name_of(Some(g)));
            let listed = async {
                let active = oc.active_sessions().await?;
                let list = oc.list_sessions(dir).await?;
                Ok::<_, crate::opencode::Error>((active, list))
            }
            .await;
            match listed {
                Ok((active, list)) => {
                    running.extend(active);
                    found.extend(list.into_iter().map(|s| (project.clone(), *guest, s)));
                }
                Err(e) => {
                    problems.push(format!("{who}: {e}"));
                    down.insert(*guest);
                }
            }
        }
        if !problems.is_empty() {
            snap.opencode_problem = Some(clean(&problems.join("; "), ERROR_CHARS, secrets));
        }
        found.sort_by(|a, b| b.2.time.updated.total_cmp(&a.2.time.updated));
        for (i, (project, guest, s)) in found.iter().enumerate() {
            let detail = if i < MAX_SESSION_DETAILS {
                backends.of_user(*guest).get_session(&s.id).await.ok()
            } else {
                None
            };
            snap.sessions.push(SessionRow {
                id: s.id.clone(),
                user: name_of(guest.or(s.telegram_user())),
                project: project.clone(),
                title: clean(s.title.as_deref().unwrap_or("(untitled)"), PREVIEW_CHARS, secrets),
                mode: detail
                    .as_ref()
                    .and_then(|d| d.agent.clone())
                    .or_else(|| s.agent.clone())
                    .unwrap_or_else(|| "?".into()),
                model: detail
                    .as_ref()
                    .and_then(|d| d.model.as_ref())
                    .map(|m| format!("{}/{}", m.provider_id, m.id))
                    .unwrap_or_else(|| "?".into()),
                running: running.contains(&s.id),
                updated_ms: s.time.updated as i64,
                queued: per_session.get(&s.id).copied().unwrap_or(0),
            });
        }

        // Active turns, oldest first.
        let titles: HashMap<&str, &str> = snap
            .sessions
            .iter()
            .map(|s| (s.id.as_str(), s.title.as_str()))
            .collect();
        for r in active_rows {
            let sid = r.session.clone().unwrap_or_default();
            let behind = per_session.get(&sid).copied().unwrap_or(1).saturating_sub(1);
            snap.turns.push(TurnRow {
                user: name_of(r.user),
                session: titles
                    .get(sid.as_str())
                    .map_or_else(|| short(&sid), |t| (*t).to_string()),
                preview: clean(&r.text, PREVIEW_CHARS, secrets),
                age_secs: ((now - r.updated_ms) / 1000).max(0),
                behind,
            });
        }

        for p in &people {
            let key = |base: &str| match p.guest {
                None => base.to_string(),
                Some(_) => format!("user:{}:{base}", p.id),
            };
            snap.users.push(UserRow {
                id: p.id,
                name: p.name.clone(),
                role: p.role,
                project: p.project.clone(),
                model: db.kv(&key(KEY_MODEL)).map(|v| clean(&v, 60, secrets)),
                effort: db.kv(&key(KEY_EFFORT)).map(|v| clean(&v, 20, secrets)),
                queued: queued.get(&p.id).copied().unwrap_or(0),
                active: active.get(&p.id).copied().unwrap_or(0),
            });
        }
        snap
    }

    /// A plain-text rendering, for `watch --once` and for tests.
    pub fn to_text(&self) -> String {
        use std::fmt::Write;
        let mut o = String::new();
        if let Some(p) = &self.db_problem {
            let _ = writeln!(o, "! queue database: {p}");
        }
        if let Some(p) = &self.opencode_problem {
            let _ = writeln!(o, "! OpenCode: {p}");
        }
        let _ = writeln!(o, "USERS");
        for u in &self.users {
            let _ = writeln!(
                o,
                "  {} ({}) project={} model={} effort={} queued={} active={}",
                u.name,
                u.role,
                u.project,
                u.model.as_deref().unwrap_or("default"),
                u.effort.as_deref().unwrap_or("default"),
                u.queued,
                u.active
            );
        }
        let _ = writeln!(o, "ACTIVE TURNS");
        for t in &self.turns {
            let _ = writeln!(
                o,
                "  {} · {} · {}s · +{} waiting · {}",
                t.user, t.session, t.age_secs, t.behind, t.preview
            );
        }
        let _ = writeln!(o, "SESSIONS");
        for s in &self.sessions {
            let _ = writeln!(
                o,
                "  {} {} [{}] {} {} {} queued={}",
                if s.running { "▶" } else { "·" },
                s.title,
                s.mode,
                s.user,
                s.project,
                s.model,
                s.queued
            );
        }
        let _ = writeln!(o, "RECENT ERRORS");
        for e in &self.errors {
            let _ = writeln!(o, "  {}s ago · {} · {} · {}", e.age_secs, e.user, e.preview, e.error);
        }
        o
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CredentialSource;
    use crate::store::{State, Store};
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    struct Env;
    impl CredentialSource for Env {
        fn env(&self, key: &str) -> Option<String> {
            match key {
                "OPENCODE_TELEGRAM_BOT_TOKEN" => Some("123:SECRET-BOT-TOKEN".into()),
                "OPENCODE_PASSWORD" => Some("s3cret-pass".into()),
                "OPENCODE_PASSWORD_7" => Some("buddy-pass".into()),
                _ => None,
            }
        }
    }

    #[test]
    fn clean_trims_collapses_and_scrubs() {
        let secrets = vec!["hunter2pw".to_string()];
        assert_eq!(clean("  a\n\tb   c ", 40, &secrets), "a b c");
        assert_eq!(clean("pw is hunter2pw ok", 40, &secrets), "pw is *** ok");
        let long = "x".repeat(100);
        let c = clean(&long, 10, &secrets);
        assert_eq!(c.chars().count(), 10);
        assert!(c.ends_with('…'));
        assert_eq!(clean("a\u{1b}[31mb", 40, &[]), "a[31mb");
    }

    /// The owner's OpenCode (`oc`) and Buddy's own, in their container (`goc`).
    async fn fixture() -> (tempfile::TempDir, Config, MockServer, MockServer) {
        let dir = tempfile::tempdir().unwrap();
        let oc = MockServer::start().await;
        let goc = MockServer::start().await;
        let db = dir.path().join("q.sqlite3");
        let cfg = Config::parse(
            &format!(
                "[telegram]\nallowed_user_id = 42\n[[telegram.users]]\nid = 7\nname = \"Buddy\"\nrole = \"admin\"\nproject = \"proj\"\n\
                 project_dir = \"/srv/buddy/proj\"\nopencode_url = \"{}\"\ncontainer = \"otb-buddy\"\nproviders = [\"claude-agent\"]\n\
                 [opencode]\nurl = \"{}\"\nproject_dir = \"/srv/proj\"\n[storage]\ndatabase = \"{}\"\n",
                goc.uri(),
                oc.uri(),
                db.display()
            ),
            &Env,
        )
        .unwrap();
        (dir, cfg, oc, goc)
    }

    #[tokio::test]
    async fn collects_read_only_and_never_leaks() {
        let (_dir, cfg, oc, goc) = fixture().await;
        let store = Store::open(&cfg.database).unwrap();
        let long = format!("{} s3cret-pass {}", "hello\nworld ".repeat(20), "x".repeat(200));
        let a = store.enqueue(1, 1, 1, &long, "ses_aaaaaa", 42).unwrap().prompt;
        store.mark_active(a.id, "ses_aaaaaa").unwrap();
        store.enqueue(2, 1, 2, "second", "ses_aaaaaa", 42).unwrap();
        let b = store
            .enqueue(3, 1, 3, "buddy prompt", "ses_telegram_u7_1", 7)
            .unwrap()
            .prompt;
        store
            .finish(b.id, State::Failed, Some("boom with 123:SECRET-BOT-TOKEN inside"))
            .unwrap();
        store.set("model", "anthropic/claude-sonnet-5-5").unwrap();
        store.set("user:7:effort", "high").unwrap();

        Mock::given(method("GET"))
            .and(path("/api/session/active"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {"ses_aaaaaa": {}}})))
            .mount(&oc)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/session"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [
                {"id": "ses_aaaaaa", "title": "Owner chat", "time": {"updated": 2000.0}, "metadata": {"createdBy": "opencode-telegram"}},
                {"id": "ses_tui", "title": "TUI", "time": {"updated": 3000.0}}
            ]})))
            .mount(&oc)
            .await;
        // Buddy's OpenCode claims its session is the owner's: it is shown as Buddy's.
        Mock::given(method("GET"))
            .and(path("/api/session"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [
                {"id": "ses_telegram_u7_1", "title": "Buddy chat", "time": {"updated": 1000.0},
                 "metadata": {"createdBy": "opencode-telegram", "telegramUser": 42}}
            ]})))
            .mount(&goc)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/session/active"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {}})))
            .mount(&goc)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/session/ses_aaaaaa"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {
                "id": "ses_aaaaaa", "agent": "build", "model": {"id": "opus", "providerID": "claude-agent"}}})))
            .mount(&oc)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/session/ses_telegram_u7_1"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"data": {"id": "ses_telegram_u7_1", "agent": "plan"}})),
            )
            .mount(&goc)
            .await;

        let db = ReadOnlyDb::open(&cfg.database).unwrap();
        let oc_client = Backends::new(&cfg).unwrap();
        let secrets = vec![cfg.telegram.token.expose().to_string(), "s3cret-pass".to_string()];
        let snap = Snapshot::collect(&cfg, &db, &oc_client, &secrets).await;

        assert_eq!(snap.db_problem, None);
        assert_eq!(snap.opencode_problem, None);
        let owner = &snap.users[0];
        assert_eq!((owner.queued, owner.active), (1, 1));
        assert_eq!(owner.model.as_deref(), Some("anthropic/claude-sonnet-5-5"));
        let buddy = &snap.users[1];
        assert_eq!((buddy.name.as_str(), buddy.queued, buddy.active), ("Buddy", 0, 0));
        assert_eq!(buddy.effort.as_deref(), Some("high"));
        assert_eq!(snap.sessions.len(), 2, "TUI sessions are not the bridge's");
        assert!(snap.sessions[0].running && snap.sessions[0].mode == "build");
        assert_eq!(snap.sessions[0].model, "claude-agent/opus");
        assert_eq!(snap.sessions[1].user, "Buddy");
        assert_eq!(snap.turns.len(), 1);
        assert_eq!(snap.turns[0].behind, 1);
        assert!(snap.turns[0].preview.chars().count() <= PREVIEW_CHARS);
        assert_eq!(snap.errors.len(), 1);
        assert_eq!(snap.errors[0].user, "Buddy");

        let text = snap.to_text();
        assert!(
            !text.contains("s3cret-pass") && !text.contains("SECRET-BOT-TOKEN"),
            "{text}"
        );
        assert!(text.contains("***"));

        // Only GETs reached either OpenCode, and Buddy's never saw the owner's sessions asked for.
        for server in [&oc, &goc] {
            assert!(
                server
                    .received_requests()
                    .await
                    .unwrap()
                    .iter()
                    .all(|r| r.method.as_str() == "GET")
            );
        }
        assert!(
            goc.received_requests()
                .await
                .unwrap()
                .iter()
                .all(|r| !r.url.path().contains("ses_aaaaaa"))
        );
        // The database handle cannot write.
        assert!(db.conn.execute("DELETE FROM prompts", []).is_err());
        assert!(db.conn.execute("INSERT INTO kv VALUES ('a','b')", []).is_err());
        assert_eq!(store.counts().unwrap().waiting, 1);
    }

    #[tokio::test]
    async fn reports_an_unreachable_opencode_and_a_missing_database() {
        let (dir, cfg, _oc, _goc) = fixture().await;
        assert!(ReadOnlyDb::open(&dir.path().join("none.sqlite3")).is_err());
        Store::open(&cfg.database).unwrap();
        let mut cfg = cfg;
        cfg.opencode.url = "http://127.0.0.1:1".into();
        let snap = Snapshot::collect(
            &cfg,
            &ReadOnlyDb::open(&cfg.database).unwrap(),
            &Backends::new(&cfg).unwrap(),
            &[],
        )
        .await;
        assert!(snap.opencode_problem.is_some());
        assert_eq!(snap.users.len(), 2);
    }

    #[test]
    fn dashboard_renders() {
        use ratatui::{Terminal, backend::TestBackend};
        let snap = Snapshot {
            users: vec![UserRow {
                id: 1,
                name: "owner".into(),
                role: "owner",
                project: "p".into(),
                model: None,
                effort: None,
                queued: 2,
                active: 1,
            }],
            opencode_problem: Some("down".into()),
            ..Default::default()
        };
        let mut t = Terminal::new(TestBackend::new(120, 40)).unwrap();
        t.draw(|f| crate::watch::draw(f, &snap)).unwrap();
        let out: String = t.backend().buffer().content().iter().map(|c| c.symbol()).collect();
        assert!(out.contains("owner") && out.contains("OpenCode: down") && out.contains("read-only"));
    }
}
