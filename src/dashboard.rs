//! The data behind `/dashboard` (and any other read-only view, such as a terminal one): what each session
//! is doing, the queue, and recent errors, for one viewer. It reads only the bridge's own store and Claude Code's
//! session API, takes the viewer as an argument and filters everything by it, so the same rules apply to
//! every front end: the owner sees everyone, an admin sees only their own sessions, queue and errors.
//!
//! Nothing here shows credentials or file contents. Paths in error text are cut down to the project folder
//! or replaced by `<path>`.

use std::collections::HashSet;

use anyhow::Result;

use crate::config::Config;
use crate::opencode::{self, SessionSummary};
use crate::store::{Failure, State, Store};

/// Sessions listed.
const MAX_SESSIONS: usize = 6;
/// Errors listed.
const MAX_ERRORS: usize = 3;

/// Who is looking, and where.
#[derive(Debug, Clone)]
pub struct Viewer {
    pub user_id: i64,
    pub owner: bool,
    /// The project folder whose sessions to list (the owner's current one, or the admin's).
    pub dir: String,
    pub project: String,
    /// The viewer's current session, marked in the list.
    pub current_session: Option<String>,
}

impl Viewer {
    /// Whether a row that belongs to `user` (none: the owner, from before multiple users) is the viewer's to see.
    fn sees(&self, user: Option<i64>) -> bool {
        self.owner || user == Some(self.user_id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRow {
    pub title: String,
    pub current: bool,
    pub build: bool,
    pub running: bool,
    pub waiting: usize,
    pub model: Option<String>,
}

/// One person's share of the queue, shown to the owner only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersonQueue {
    pub name: String,
    pub running: usize,
    pub waiting: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub project: String,
    pub sessions: Vec<SessionRow>,
    pub running: usize,
    pub waiting: usize,
    pub max_parallel: usize,
    pub people: Vec<PersonQueue>,
    /// (age in ms, scrubbed error), newest first.
    pub errors: Vec<(i64, String)>,
}

/// Replace absolute paths in `text`: the project folder becomes `.`, any other path `<path>`.
pub fn scrub(text: &str, project_dir: &str) -> String {
    let text = if project_dir.len() > 1 {
        text.replace(project_dir, ".")
    } else {
        text.to_string()
    };
    text.split_whitespace()
        .map(|w| {
            let bare = w.trim_matches(|c: char| !c.is_alphanumeric() && c != '/' && c != '.' && c != '_' && c != '-');
            if bare.starts_with('/') && bare.len() > 1 && bare.matches('/').count() >= 1 && !bare.starts_with("//") {
                w.replace(bare, "<path>")
            } else {
                w.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(120)
        .collect()
}

pub async fn collect(
    store: &Store,
    oc: &opencode::Client,
    cfg: &Config,
    viewer: &Viewer,
    now_ms: i64,
) -> Result<Snapshot> {
    let pending: Vec<_> = store
        .pending()?
        .into_iter()
        .filter(|p| viewer.sees(p.user_id))
        .collect();
    let running = pending.iter().filter(|p| p.state == State::Active).count();
    let waiting = pending.iter().filter(|p| p.state == State::Queued).count();

    let mine = |s: &SessionSummary| match s.telegram_user() {
        // Like /sessions: a person's own sessions (older ones without a user are the owner's).
        None => viewer.owner,
        Some(u) => u == viewer.user_id,
    };
    let sessions: Vec<SessionSummary> = oc
        .list_sessions(&viewer.dir)
        .await?
        .into_iter()
        .filter(|s| mine(s))
        .take(MAX_SESSIONS)
        .collect();
    let active: HashSet<String> = oc.active_ids().await.unwrap_or_default().into_iter().collect();
    let mut rows = Vec::new();
    for s in &sessions {
        let model = match oc.get_session(&s.id).await {
            Ok(info) => info.model.map(|m| match m.variant.filter(|v| v != "default") {
                Some(v) => format!("{}/{} {v}", m.provider_id, m.id),
                None => format!("{}/{}", m.provider_id, m.id),
            }),
            Err(_) => None,
        };
        rows.push(SessionRow {
            title: s
                .title
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .unwrap_or("(untitled)")
                .chars()
                .take(40)
                .collect(),
            current: viewer.current_session.as_deref() == Some(s.id.as_str()),
            build: s.agent.as_deref() == Some("build"),
            running: active.contains(&s.id),
            waiting: pending
                .iter()
                .filter(|p| p.state == State::Queued && p.session_id.as_deref() == Some(s.id.as_str()))
                .count(),
            model,
        });
    }

    let mut people = Vec::new();
    if viewer.owner {
        let owner_id = cfg.telegram.allowed_user_id;
        let share = |who: Option<i64>| {
            let theirs = |p: &&crate::store::Prompt| match who {
                None => p.user_id.is_none() || p.user_id == Some(owner_id),
                Some(id) => p.user_id == Some(id),
            };
            (
                pending
                    .iter()
                    .filter(theirs)
                    .filter(|p| p.state == State::Active)
                    .count(),
                pending
                    .iter()
                    .filter(theirs)
                    .filter(|p| p.state == State::Queued)
                    .count(),
            )
        };
        let (r, w) = share(None);
        people.push(PersonQueue {
            name: "you".into(),
            running: r,
            waiting: w,
        });
        for g in &cfg.telegram.guests {
            let (r, w) = share(Some(g.id));
            people.push(PersonQueue {
                name: if g.name.is_empty() {
                    g.id.to_string()
                } else {
                    g.name.clone()
                },
                running: r,
                waiting: w,
            });
        }
    }

    let errors = store
        .recent_failures(30)?
        .into_iter()
        .filter(|f: &Failure| viewer.sees(f.user_id))
        .take(MAX_ERRORS)
        .map(|f| (now_ms - f.at_ms, scrub(&f.error, &viewer.dir)))
        .collect();

    Ok(Snapshot {
        project: viewer.project.clone(),
        sessions: rows,
        running,
        waiting,
        max_parallel: cfg.opencode.max_parallel,
        people,
        errors,
    })
}

fn age(ms: i64) -> String {
    let s = (ms / 1000).max(0);
    match s {
        0..=59 => format!("{s}s ago"),
        60..=3599 => format!("{}m ago", s / 60),
        3600..=86399 => format!("{}h ago", s / 3600),
        _ => format!("{}d ago", s / 86400),
    }
}

/// Plain text for Telegram or a terminal.
pub fn render(s: &Snapshot, clock: &str) -> String {
    let mut out = vec![format!("📊 Dashboard · {} · {clock}", s.project)];
    out.push(format!(
        "Running {} of {} · waiting {}",
        s.running, s.max_parallel, s.waiting
    ));
    out.push(String::new());
    if s.sessions.is_empty() {
        out.push("No sessions yet.".into());
    }
    for (i, r) in s.sessions.iter().enumerate() {
        let state = if r.running {
            "running"
        } else if r.waiting > 0 {
            "waiting"
        } else {
            "idle"
        };
        let mode = if r.build { "🔨 build" } else { "📝 plan" };
        let queued = if r.waiting > 0 {
            format!(" · {} queued", r.waiting)
        } else {
            String::new()
        };
        let current = if r.current { " ✅" } else { "" };
        out.push(format!("{}. {}{current}\n   {state}{queued} · {mode}", i + 1, r.title));
        if let Some(m) = &r.model {
            out.push(format!("   {m}"));
        }
    }
    if s.people.len() > 1 {
        out.push(String::new());
        out.push("Queues:".into());
        for p in &s.people {
            out.push(format!("• {}: {} running, {} waiting", p.name, p.running, p.waiting));
        }
    }
    out.push(String::new());
    if s.errors.is_empty() {
        out.push("No recent errors.".into());
    } else {
        out.push("Recent errors:".into());
        for (ms, e) in &s.errors {
            out.push(format!("• {}: {e}", age(*ms)));
        }
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_cut_down() {
        assert_eq!(
            scrub("cannot read /srv/p/src/lib.rs: denied", "/srv/p"),
            "cannot read ./src/lib.rs: denied"
        );
        assert_eq!(
            scrub(
                "failed at /home/alice/.config/opencode-telegram/credentials/token",
                "/srv/p"
            ),
            "failed at <path>"
        );
        assert_eq!(scrub("plain text, no paths", "/srv/p"), "plain text, no paths");
    }

    #[test]
    fn renders_sessions_queues_and_errors() {
        let s = Snapshot {
            project: "myproject".into(),
            sessions: vec![SessionRow {
                title: "Fix login".into(),
                current: true,
                build: true,
                running: true,
                waiting: 2,
                model: Some("claude-agent/sonnet high".into()),
            }],
            running: 1,
            waiting: 2,
            max_parallel: 3,
            people: vec![
                PersonQueue {
                    name: "you".into(),
                    running: 1,
                    waiting: 2,
                },
                PersonQueue {
                    name: "buddy".into(),
                    running: 0,
                    waiting: 0,
                },
            ],
            errors: vec![(125_000, "boom".into())],
        };
        let text = render(&s, "12:00:00 UTC");
        assert!(text.starts_with("📊 Dashboard · myproject · 12:00:00 UTC\nRunning 1 of 3 · waiting 2"));
        assert!(text.contains("1. Fix login ✅\n   running · 2 queued · 🔨 build\n   claude-agent/sonnet high"));
        assert!(text.contains("• buddy: 0 running, 0 waiting"));
        assert!(text.contains("• 2m ago: boom"));
    }
}
