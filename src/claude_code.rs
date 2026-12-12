//! The Claude Code backend: the `claude` CLI behind a small loopback service that speaks the subset of the
//! OpenCode V2 HTTP API the bridge uses.
//!
//! The bridge never learns the difference: `opencode::Client` talks to this service exactly as it would to Claude Code,
//! so queueing, idempotent message IDs, delivery, modes and the permission fence all keep their code. Each prompt is
//! one `claude -p` run (`--session-id` the first time, `--resume` afterwards), one at a time per session, in the
//! session's folder.
//!
//! **The fence.** The session's permission rules (the same list the bridge already computes for plan, build and
//! admin levels, see `config::build_permissions`) are translated into Claude Code's own flags by [`fence`]: the
//! built-in tool list (`--tools`), what may run without asking (`--allowedTools`), what is refused whatever settings
//! say (`--disallowedTools`, including `Read(...)` and `Edit(...)` patterns for secret and dot files), extra folders
//! (`--add-dir`, only the rules' `external_directory` allows) and `--permission-mode dontAsk`, so nothing is ever
//! left to ask. A tool the rules do not allow is never offered. Project and user settings files are not loaded.
//! Where the translation is looser than Claude Code's rules, it is stricter instead (see the tests).
//!
//! The service listens on 127.0.0.1 on a random port and wants a random password that only this process knows.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;
use tokio::sync::Notify;

use crate::config::Secret;
use crate::opencode::PermissionRule;

/// The provider ID the models are listed under: the one Claude Code's Claude Agent provider uses, so an existing
/// `[opencode.model]` or an admin's `providers = ["claude-agent"]` keeps working after switching backend.
pub const PROVIDER: &str = "claude-agent";
const MODELS: &[&str] = &["opus", "sonnet", "haiku", "fable"];
const EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
/// A turn that runs longer than this is stopped.
const MAX_TURN: Duration = Duration::from_secs(3 * 3600);
const MAX_BODY: usize = 64 << 20;

// ---------------------------------------------------------------------------------------------------------------
// The fence: permission rules -> Claude Code flags

/// Claude Code's last-match-wins evaluation with `*` globs (`*` also matches `/`).
fn glob(pattern: &str, text: &str) -> bool {
    let (mut p, mut t, mut star, mut mark) = (0, 0, None, 0);
    let (pb, tb) = (pattern.as_bytes(), text.as_bytes());
    while t < tb.len() {
        if p < pb.len() && pb[p] == b'*' {
            star = Some(p);
            mark = t;
            p += 1;
        } else if p < pb.len() && pb[p] == tb[t] {
            p += 1;
            t += 1;
        } else if let Some(sp) = star {
            p = sp + 1;
            mark += 1;
            t = mark;
        } else {
            return false;
        }
    }
    pb[p..].iter().all(|&c| c == b'*')
}

fn allowed(rules: &[PermissionRule], action: &str) -> bool {
    rules
        .iter()
        .rev()
        .find(|r| glob(&r.action, action) && glob(&r.resource, "*"))
        .is_some_and(|r| r.effect == "allow")
}

/// What one `claude` run is allowed to do.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Fence {
    /// Built-in tools offered at all (and allowed without asking).
    pub tools: Vec<String>,
    /// Refused whatever else says.
    pub disallowed: Vec<String>,
    /// Extra folders (the rules' `external_directory` allows).
    pub add_dirs: Vec<String>,
}

/// Claude Code path patterns for a Claude Code resource pattern (`*` matches `/` there, so `*.env` is any `.env`).
fn path_patterns(tool: &str, resource: &str) -> Vec<String> {
    let rem = resource.strip_prefix("*/").unwrap_or(resource);
    let mut bases = vec![rem.to_string()];
    // A `*` inside the pattern also matches `/` there (`*service-account*.json` is `service-account-keys/prod.json`
    // too), but a gitignore `*` stops at `/`: add the version where that star spans folders.
    for (i, c) in rem.char_indices() {
        if c == '*' && i > 0 && i + 1 < rem.len() {
            bases.push(format!("{}*/**/*{}", &rem[..i], &rem[i + 1..]));
        }
    }
    bases
        .into_iter()
        .flat_map(|b| [format!("{tool}(**/{b})"), format!("{tool}(**/{b}/**)")])
        .collect()
}

/// Translate session rules into flags. Never looser than the rules: a blanket allow turns a tool on, and every
/// `deny` with a path pattern for `read` or `edit` becomes a refusal for the matching Claude tools, even where a
/// later `allow` narrowed it back (stricter, not looser).
pub fn fence(rules: &[PermissionRule]) -> Fence {
    let mut f = Fence::default();
    let tool_map: &[(&str, &[&str])] = &[
        ("read", &["Read"]),
        ("grep", &["Grep"]),
        ("glob", &["Glob"]),
        ("todowrite", &["TodoWrite"]),
        ("edit", &["Edit", "Write", "MultiEdit", "NotebookEdit"]),
        ("shell", &["Bash"]),
    ];
    for (action, tools) in tool_map {
        for t in *tools {
            if allowed(rules, action) {
                f.tools.push((*t).to_string());
            } else {
                f.disallowed.push((*t).to_string());
            }
        }
    }
    // Never available in any mode: subagents, the web, tasks that outlive the turn.
    for t in [
        "Task",
        "Agent",
        "WebFetch",
        "WebSearch",
        "Skill",
        "SlashCommand",
        "BashOutput",
        "KillShell",
    ] {
        f.disallowed.push(t.into());
    }
    for r in rules {
        if r.effect != "deny" || r.resource == "*" {
            continue;
        }
        match r.action.as_str() {
            "read" => {
                // Claude applies Read rules to its search tools too.
                f.disallowed.extend(path_patterns("Read", &r.resource));
            }
            "edit" => {
                for t in ["Edit", "Write", "MultiEdit", "NotebookEdit"] {
                    f.disallowed.extend(path_patterns(t, &r.resource));
                }
            }
            _ => {}
        }
    }
    for r in rules {
        if r.action != "external_directory" || r.effect != "allow" || r.resource == "*" {
            continue;
        }
        let dir = r.resource.strip_suffix("/*").unwrap_or(&r.resource);
        let p = Path::new(dir);
        let plain = p.is_absolute()
            && !dir.contains('*')
            && !p.components().any(|c| matches!(c, std::path::Component::ParentDir));
        if plain && !f.add_dirs.iter().any(|d| d == dir) {
            f.add_dirs.push(dir.to_string());
        }
    }
    f
}

/// The fence for a session: only a `build` agent may use write tools, whatever the rules say (defence in depth: the
/// bridge keeps agent and rules together).
pub fn fence_for(agent: &str, rules: &[PermissionRule]) -> Fence {
    let mut f = fence(rules);
    if agent != "build" {
        for t in ["Edit", "Write", "MultiEdit", "NotebookEdit", "Bash"] {
            if let Some(i) = f.tools.iter().position(|x| x == t) {
                f.tools.remove(i);
                f.disallowed.push(t.to_string());
            }
        }
    }
    f
}

// ---------------------------------------------------------------------------------------------------------------
// State

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Session {
    id: String,
    claude_id: String,
    title: Option<String>,
    directory: String,
    agent: String,
    model: Option<Value>,
    permissions: Vec<PermissionRule>,
    metadata: Value,
    archived: bool,
    created: f64,
    updated: f64,
    /// Whether the first turn has run (so the next one resumes).
    started: bool,
    messages: Vec<Value>,
    #[serde(skip)]
    queue: Vec<Pending>,
    #[serde(skip)]
    running: Option<Arc<Notify>>,
}

#[derive(Debug, Clone)]
struct Pending {
    id: String,
    text: String,
    files: Vec<Value>,
    compact: bool,
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    sessions: BTreeMap<String, Session>,
    #[serde(skip)]
    counter: u64,
}

struct Shared {
    state: Mutex<State>,
    file: PathBuf,
    command: String,
    agent: String,
    password: String,
    idle: Notify,
}

fn now_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_millis() as f64)
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut b);
    }
    b
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn new_uuid() -> String {
    let mut b = random_bytes::<16>();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = hex(&b);
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

impl Shared {
    fn save(&self, st: &State) {
        let Ok(text) = serde_json::to_vec(st) else { return };
        let tmp = self.file.with_extension("tmp");
        let write = || -> std::io::Result<()> {
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            std::io::Write::write_all(&mut f, &text)?;
            std::fs::rename(&tmp, &self.file)
        };
        if let Err(e) = write() {
            tracing::warn!("cannot save Claude Code session state: {e}");
        }
    }

    fn next_id(st: &mut State, prefix: &str) -> String {
        st.counter += 1;
        format!("{prefix}_cc{:013}{:04}", now_ms() as u64, st.counter)
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Starting

/// A running service.
pub struct Service {
    pub url: String,
    pub password: Secret,
}

/// Start the service on a random loopback port. State (sessions and history) lives in `state_dir`.
pub async fn start(command: &str, agent: &str, state_dir: &Path) -> Result<Service> {
    std::fs::create_dir_all(state_dir).with_context(|| format!("cannot create {}", state_dir.display()))?;
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(state_dir, std::fs::Permissions::from_mode(0o700));
    }
    let file = state_dir.join("sessions.json");
    let mut state: State = match std::fs::read(&file) {
        Ok(b) => serde_json::from_slice(&b).context("cannot read the saved Claude Code sessions")?,
        Err(_) => State::default(),
    };
    // A turn that was running when the bridge stopped never ended: say so, so nobody waits for it.
    for s in state.sessions.values_mut() {
        let open = s.messages.iter().rposition(|m| m["type"] == "user");
        let closed = s.messages.iter().rposition(|m| m["type"] == "idle");
        if let Some(u) = open
            && closed.is_none_or(|c| c < u)
        {
            s.messages.push(json!({
                "id": format!("msg_cc_restart_{}", s.messages.len()), "type": "idle", "outcome": "failed",
                "time": {"created": now_ms()},
                "error": {"message": "the bridge restarted while this turn was running"},
            }));
        }
    }
    // A service started by systemd often has a shorter PATH than a login shell (no ~/.local/bin): say so now, not
    // on the first prompt.
    match tokio::time::timeout(
        Duration::from_secs(30),
        Command::new(command)
            .arg("--version")
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    {
        Ok(Ok(o)) if o.status.success() => {}
        _ => anyhow::bail!(
            "cannot run `{command}`: install Claude Code, or set opencode.claude_command to its full path \
             (a service started by systemd may not have ~/.local/bin on its PATH)"
        ),
    }
    // The password and session IDs come from here: refuse to start without it.
    {
        use std::io::Read;
        let mut probe = [0u8; 1];
        std::fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut probe))
            .context("cannot read /dev/urandom")?;
    }
    let password = hex(&random_bytes::<24>());
    let shared = Arc::new(Shared {
        state: Mutex::new(state),
        file,
        command: command.to_string(),
        agent: agent.to_string(),
        password: password.clone(),
        idle: Notify::new(),
    });
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .context("cannot listen on loopback")?;
    let port = listener.local_addr()?.port();
    let slots = Arc::new(tokio::sync::Semaphore::new(64));
    tokio::spawn(async move {
        loop {
            let Ok(permit) = slots.clone().acquire_owned().await else {
                return;
            };
            let sock = match listener.accept().await {
                Ok((sock, _)) => sock,
                Err(_) => {
                    // Out of file descriptors, say: don't spin.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            let shared = shared.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let _ = tokio::time::timeout(Duration::from_secs(900), serve(sock, shared)).await;
            });
        }
    });
    Ok(Service {
        url: format!("http://127.0.0.1:{port}"),
        password: Secret::new(password),
    })
}

// ---------------------------------------------------------------------------------------------------------------
// HTTP

struct Request {
    method: String,
    path: String,
    query: Vec<(String, String)>,
    auth_ok: bool,
    body: Value,
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let hexv = |c: u8| (c as char).to_digit(16).map(|v| v as u8);
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() && hexv(b[i + 1]).is_some() && hexv(b[i + 2]).is_some() => {
                out.push(hexv(b[i + 1]).unwrap() * 16 + hexv(b[i + 2]).unwrap());
                i += 3;
                continue;
            }
            b'+' => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn read_request(sock: &mut TcpStream, password: &str) -> Option<Request> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    let head_end = loop {
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p;
        }
        if buf.len() > 64 * 1024 {
            return None;
        }
        let n = sock.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let method = first.next()?.to_string();
    let target = first.next()?.to_string();
    let (path, q) = target.split_once('?').unwrap_or((&target, ""));
    let query = q
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (pct_decode(k), pct_decode(v))
        })
        .collect();
    let mut len = 0usize;
    let mut auth_ok = false;
    for l in lines {
        let Some((k, v)) = l.split_once(':') else { continue };
        let v = v.trim();
        if k.eq_ignore_ascii_case("content-length") {
            len = v.parse().ok()?;
        } else if k.eq_ignore_ascii_case("authorization")
            && let Some(b64) = v.strip_prefix("Basic ")
            && let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(b64.trim())
        {
            let want = format!("opencode:{password}");
            // Same length first, then every byte, so the compare time doesn't depend on where they differ.
            auth_ok = raw.len() == want.len() && raw.iter().zip(want.bytes()).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0;
        }
    }
    if len > MAX_BODY {
        return None;
    }
    if !auth_ok {
        // Nothing is read for someone without the password.
        return Some(Request {
            method,
            path: String::new(),
            query: vec![],
            auth_ok,
            body: Value::Null,
        });
    }
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < len {
        let n = sock.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(len);
    let body = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body).unwrap_or(Value::Null)
    };
    Some(Request {
        method,
        path: pct_decode(path),
        query,
        auth_ok,
        body,
    })
}

async fn write_response(sock: &mut TcpStream, status: u16, body: &Value) {
    let text = body.to_string();
    let reason = match status {
        200 => "OK",
        401 => "Unauthorized",
        404 => "Not Found",
        408 => "Request Timeout",
        501 => "Not Implemented",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        text.len()
    );
    let _ = sock.write_all(head.as_bytes()).await;
    let _ = sock.write_all(text.as_bytes()).await;
    let _ = sock.shutdown().await;
}

async fn serve(mut sock: TcpStream, shared: Arc<Shared>) {
    // The whole request (head and body) must arrive within a minute.
    let req = tokio::time::timeout(Duration::from_secs(60), read_request(&mut sock, &shared.password)).await;
    let Ok(Some(req)) = req else {
        return;
    };
    let (status, body) = if req.auth_ok {
        route(&shared, &req).await
    } else {
        err(401, "Unauthorized", "missing or wrong credentials")
    };
    write_response(&mut sock, status, &body).await;
}

fn err(status: u16, tag: &str, message: &str) -> (u16, Value) {
    (status, json!({ "_tag": tag, "message": message }))
}

fn q<'a>(req: &'a Request, key: &str) -> Option<&'a str> {
    req.query.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

fn model_list() -> Vec<Value> {
    MODELS
        .iter()
        .map(|m| {
            let mut variants = vec![json!({"id": "default"})];
            variants.extend(EFFORTS.iter().map(|e| json!({"id": e})));
            json!({"id": m, "modelID": m, "providerID": PROVIDER, "name": format!("Claude {m}"), "variants": variants})
        })
        .collect()
}

fn session_json(s: &Session) -> Value {
    let mut v = json!({
        "id": s.id, "title": s.title, "location": {"directory": s.directory}, "agent": s.agent,
        "permissions": s.permissions, "metadata": s.metadata, "archived": s.archived,
        "time": {"created": s.created, "updated": s.updated},
    });
    if let Some(m) = &s.model {
        v["model"] = m.clone();
    }
    v
}

/// The session title from the first prompt: only the person's own words. The bridge appends notes (`[Note from the
/// Telegram bridge: …]`, see `bridge::admin_note` and `mode::folders_note`) after them; those are never part of a title.
fn short_title(text: &str) -> String {
    let text = text.split("\n\n[Note from the Telegram bridge:").next().unwrap_or(text);
    let one: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    one.chars().take(60).collect()
}

async fn route(shared: &Arc<Shared>, req: &Request) -> (u16, Value) {
    let segs: Vec<&str> = req.path.trim_matches('/').split('/').collect();
    let m = req.method.as_str();
    match (m, segs.as_slice()) {
        ("GET", ["api", "agent"]) => {
            let mut ids = vec!["plan".to_string(), "build".to_string()];
            if !ids.contains(&shared.agent) {
                ids.push(shared.agent.clone());
            }
            (
                200,
                json!({"data": ids.iter().map(|i| json!({"id": i})).collect::<Vec<_>>()}),
            )
        }
        ("GET", ["api", "model"]) => (200, json!({"data": model_list()})),
        ("GET", ["api", "model", "default"]) => (200, json!({"data": model_list().into_iter().nth(1)})),
        ("GET", ["api", "experimental", "job"]) => (200, json!({"data": []})),
        ("POST", ["api", "experimental", "generate", "text"]) => {
            let prompt = req.body["prompt"].as_str().unwrap_or("");
            let model = req.body["model"]["id"].as_str();
            let effort = req.body["model"]["variant"].as_str();
            generate(shared, None, prompt, model, effort).await
        }
        ("GET", ["api", "session", "active"]) => {
            let st = shared.state.lock().unwrap();
            let map: serde_json::Map<String, Value> = st
                .sessions
                .values()
                .filter(|s| s.running.is_some())
                .map(|s| (s.id.clone(), json!({})))
                .collect();
            (200, json!({"data": map}))
        }
        ("POST", ["api", "session"]) => create_session(shared, &req.body),
        ("GET", ["api", "session"]) => {
            let st = shared.state.lock().unwrap();
            let dir = q(req, "directory");
            let archived = q(req, "archived") == Some("true");
            let desc = q(req, "order") != Some("asc");
            let limit = q(req, "limit").and_then(|l| l.parse().ok()).unwrap_or(50usize);
            let mut list: Vec<&Session> = st
                .sessions
                .values()
                .filter(|s| dir.is_none_or(|d| s.directory == d) && s.archived == archived)
                .collect();
            list.sort_by(|a, b| a.updated.total_cmp(&b.updated));
            if desc {
                list.reverse();
            }
            let data: Vec<Value> = list.into_iter().take(limit).map(session_json).collect();
            (200, json!({"data": data}))
        }
        ("GET", ["api", "session", id]) => {
            let st = shared.state.lock().unwrap();
            match st.sessions.get(*id) {
                Some(s) => (200, json!({"data": session_json(s)})),
                None => err(404, "NotFound", "no such session"),
            }
        }
        ("PATCH", ["api", "session", id]) => {
            let mut st = shared.state.lock().unwrap();
            let Some(s) = st.sessions.get_mut(*id) else {
                return err(404, "NotFound", "no such session");
            };
            if let Some(p) = req.body.get("permissions") {
                match serde_json::from_value(p.clone()) {
                    Ok(rules) => s.permissions = rules,
                    Err(_) => return err(400, "BadRequest", "the permission rules are not valid"),
                }
            }
            if let Some(a) = req.body.get("archived").and_then(Value::as_bool) {
                s.archived = a;
            }
            let out = session_json(s);
            shared.save(&st);
            (200, json!({"data": out}))
        }
        ("POST", ["api", "session", id, "model"]) => {
            let mut st = shared.state.lock().unwrap();
            let Some(s) = st.sessions.get_mut(*id) else {
                return err(404, "NotFound", "no such session");
            };
            s.model = req.body.get("model").cloned();
            shared.save(&st);
            (200, json!({}))
        }
        ("POST", ["api", "session", id, "agent"]) => {
            let mut st = shared.state.lock().unwrap();
            let Some(s) = st.sessions.get_mut(*id) else {
                return err(404, "NotFound", "no such session");
            };
            if let Some(a) = req.body["agent"].as_str() {
                s.agent = a.to_string();
            }
            shared.save(&st);
            (200, json!({}))
        }
        ("GET", ["api", "session", id, "message"]) => list_messages(shared, id, req),
        ("GET", ["api", "session", id, "message", mid]) => {
            let st = shared.state.lock().unwrap();
            let Some(s) = st.sessions.get(*id) else {
                return err(404, "NotFound", "no such session");
            };
            match s.messages.iter().find(|m| m["id"] == *mid) {
                Some(m) => (200, json!({"data": m})),
                None => err(404, "NotFound", "no such message"),
            }
        }
        ("POST", ["api", "session", id, "prompt"]) => {
            let Some(mid) = req.body["id"].as_str() else {
                return err(400, "BadRequest", "missing message id");
            };
            let files = req.body["files"].as_array().cloned().unwrap_or_default();
            let text = req.body["text"].as_str().unwrap_or("").to_string();
            enqueue(shared, id, mid, text, files, false)
        }
        ("POST", ["api", "session", id, "compact"]) => {
            let Some(mid) = req.body["id"].as_str() else {
                return err(400, "BadRequest", "missing message id");
            };
            enqueue(shared, id, mid, "/compact".into(), vec![], true)
        }
        ("POST", ["api", "session", id, "interrupt"]) => {
            let st = shared.state.lock().unwrap();
            let Some(s) = st.sessions.get(*id) else {
                return err(404, "NotFound", "no such session");
            };
            let was = s.running.clone();
            drop(st);
            if let Some(n) = &was {
                n.notify_one();
            }
            (200, json!({"interrupted": was.is_some()}))
        }
        ("POST", ["api", "experimental", "session", id, "wait"]) => {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(600);
            loop {
                let notified = shared.idle.notified();
                {
                    let st = shared.state.lock().unwrap();
                    match st.sessions.get(*id) {
                        None => return err(404, "NotFound", "no such session"),
                        Some(s) if s.running.is_none() => return (200, json!({})),
                        _ => {}
                    }
                }
                if tokio::time::timeout_at(deadline, notified).await.is_err() {
                    return err(408, "Timeout", "the session is still running");
                }
            }
        }
        ("POST", ["api", "session", id, "generate"]) => {
            let prompt = req.body["prompt"].as_str().unwrap_or("");
            generate(shared, Some(id), prompt, None, None).await
        }
        ("POST", ["api", "session", _, "revert", _]) => err(
            501,
            "Unsupported",
            "reverting a turn is not available with the Claude Code backend",
        ),
        _ => err(404, "NotFound", "no such route"),
    }
}

fn create_session(shared: &Arc<Shared>, body: &Value) -> (u16, Value) {
    let mut st = shared.state.lock().unwrap();
    let id = match body["id"].as_str() {
        Some(i) if !i.is_empty() => i.to_string(),
        _ => Shared::next_id(&mut st, "ses"),
    };
    // An existing ID returns the existing session, so a redelivered update reuses it.
    if let Some(s) = st.sessions.get(&id) {
        return (200, json!({"data": session_json(s)}));
    }
    let Some(dir) = body["location"]["directory"].as_str() else {
        return err(400, "BadRequest", "missing location.directory");
    };
    let now = now_ms();
    let s = Session {
        id: id.clone(),
        claude_id: new_uuid(),
        title: None,
        directory: dir.to_string(),
        agent: body["agent"].as_str().unwrap_or("plan").to_string(),
        model: body.get("model").cloned().filter(|m| !m.is_null()),
        permissions: serde_json::from_value(body["permissions"].clone()).unwrap_or_default(),
        metadata: body.get("metadata").cloned().unwrap_or(Value::Null),
        archived: false,
        created: now,
        updated: now,
        started: false,
        messages: vec![],
        queue: vec![],
        running: None,
    };
    let out = session_json(&s);
    st.sessions.insert(id, s);
    shared.save(&st);
    (200, json!({"data": out}))
}

fn list_messages(shared: &Arc<Shared>, id: &str, req: &Request) -> (u16, Value) {
    let st = shared.state.lock().unwrap();
    let Some(s) = st.sessions.get(id) else {
        return err(404, "NotFound", "no such session");
    };
    let limit = q(req, "limit").and_then(|l| l.parse().ok()).unwrap_or(50usize).max(1);
    let desc = q(req, "order") != Some("asc");
    let kind = q(req, "type");
    let mut idx: Vec<usize> = (0..s.messages.len())
        .filter(|&i| kind.is_none_or(|k| s.messages[i]["type"] == k))
        .collect();
    if desc {
        idx.reverse();
    }
    // The cursor is the ID of the last message of the previous page.
    if let Some(c) = q(req, "cursor") {
        match idx.iter().position(|&i| s.messages[i]["id"] == c) {
            Some(p) => idx = idx.split_off(p + 1),
            None => idx.clear(),
        }
    }
    let more = idx.len() > limit;
    idx.truncate(limit);
    let next = if more {
        idx.last()
            .and_then(|&i| s.messages[i]["id"].as_str().map(str::to_string))
    } else {
        None
    };
    let data: Vec<&Value> = idx.iter().map(|&i| &s.messages[i]).collect();
    (200, json!({"data": data, "cursor": {"next": next}}))
}

fn enqueue(
    shared: &Arc<Shared>,
    session: &str,
    mid: &str,
    text: String,
    files: Vec<Value>,
    compact: bool,
) -> (u16, Value) {
    let mut st = shared.state.lock().unwrap();
    let Some(s) = st.sessions.get_mut(session) else {
        return err(404, "NotFound", "no such session");
    };
    // The same message ID is the same message.
    if s.messages.iter().any(|m| m["id"] == mid) || s.queue.iter().any(|p| p.id == mid) {
        return (200, json!({}));
    }
    s.queue.push(Pending {
        id: mid.to_string(),
        text,
        files,
        compact,
    });
    if s.running.is_none() {
        let stop = Arc::new(Notify::new());
        s.running = Some(stop.clone());
        let (shared, id) = (shared.clone(), session.to_string());
        tokio::spawn(async move { worker(shared, id, stop).await });
    }
    (200, json!({}))
}

// ---------------------------------------------------------------------------------------------------------------
// Running claude

/// The environment a run gets: no bridge secrets, only what the CLI needs to find its login and the network.
fn child_env(cmd: &mut Command) {
    cmd.env_clear();
    for key in [
        "PATH",
        "HOME",
        "USER",
        "LOGNAME",
        "LANG",
        "LC_ALL",
        "TMPDIR",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "XDG_CACHE_HOME",
        "XDG_RUNTIME_DIR",
        "CLAUDE_CONFIG_DIR",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_BASE_URL",
        "HTTPS_PROXY",
        "HTTP_PROXY",
        "NO_PROXY",
        "SSL_CERT_FILE",
        "NODE_EXTRA_CA_CERTS",
    ] {
        if let Ok(v) = std::env::var(key) {
            cmd.env(key, v);
        }
    }
}

fn model_args(model: Option<&Value>, cmd: &mut Command) {
    let Some(m) = model else { return };
    if let Some(id) = m["id"].as_str()
        && id.chars().all(|c| c.is_ascii_alphanumeric() || "-_.[]".contains(c))
        && !id.starts_with('-')
    {
        cmd.arg("--model").arg(id);
    }
    if let Some(v) = m["variant"].as_str()
        && EFFORTS.contains(&v)
    {
        cmd.arg("--effort").arg(v);
    }
}

fn fence_args(f: &Fence, cmd: &mut Command) {
    cmd.arg("--permission-mode").arg("dontAsk");
    // Confines the file tools (Read, Grep, Glob, Edit, Write) to the session's folder and its `--add-dir` folders.
    // The tool-wide allows below say nothing about where: without this, plan mode could read `~/.ssh` and an
    // edits-level admin could write the bridge's config.
    cmd.arg("--restricted");
    // `--tools ""` offers no built-in tool at all.
    cmd.arg("--tools").arg(f.tools.join(","));
    if !f.tools.is_empty() {
        cmd.arg("--allowedTools").arg(f.tools.join(","));
    }
    cmd.arg("--disallowedTools").arg(f.disallowed.join(","));
    for d in &f.add_dirs {
        cmd.arg("--add-dir").arg(d);
    }
    // No settings files (hooks and allow rules in them could widen the fence) and no MCP servers.
    cmd.arg("--setting-sources").arg("");
    cmd.arg("--strict-mcp-config");
}

/// The stdin of a prompt: plain text, or one stream-json user message when files come along.
fn stdin_for(text: &str, files: &[Value]) -> (String, bool) {
    if files.is_empty() {
        return (text.to_string(), false);
    }
    let mut content = vec![];
    let mut text = text.to_string();
    for f in files {
        let uri = f["uri"].as_str().unwrap_or("");
        let name = f["name"].as_str().unwrap_or("file");
        let Some((meta, data)) = uri.strip_prefix("data:").and_then(|r| r.split_once(";base64,")) else {
            // Only inline data is ever passed on, never a path or a URL.
            continue;
        };
        if meta.starts_with("image/") {
            content.push(json!({"type": "image", "source": {"type": "base64", "media_type": meta, "data": data}}));
        } else if meta == "application/pdf" {
            content.push(json!({"type": "document", "source": {"type": "base64", "media_type": meta, "data": data}}));
        } else if let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(data) {
            text.push_str(&format!(
                "\n\n[Attached file {name}]\n```\n{}\n```",
                String::from_utf8_lossy(&raw).replace("```", "'''")
            ));
        }
    }
    content.insert(0, json!({"type": "text", "text": text}));
    let line = json!({"type": "user", "message": {"role": "user", "content": content}});
    (format!("{line}\n"), true)
}

struct Outcome {
    outcome: &'static str,
    error: Option<String>,
}

fn clean_err(s: &str) -> String {
    let t: String = s.chars().filter(|c| !c.is_control() || *c == '\n').collect();
    // Absolute paths never reach a chat.
    crate::dashboard::scrub(t.trim(), "").chars().take(300).collect()
}

async fn worker(shared: Arc<Shared>, id: String, stop: Arc<Notify>) {
    loop {
        let next = {
            let mut st = shared.state.lock().unwrap();
            let Some(s) = st.sessions.get_mut(&id) else { return };
            if s.queue.is_empty() {
                s.running = None;
                shared.save(&st);
                shared.idle.notify_waiters();
                return;
            }
            Some(s.queue.remove(0))
        };
        let Some(p) = next else { return };
        run_turn(&shared, &id, p, &stop).await;
    }
}

fn push_message(shared: &Shared, id: &str, msg: Value) {
    let mut st = shared.state.lock().unwrap();
    if let Some(s) = st.sessions.get_mut(id) {
        s.updated = now_ms();
        s.messages.push(msg);
        shared.save(&st);
    }
}

async fn run_turn(shared: &Arc<Shared>, sid: &str, p: Pending, stop: &Arc<Notify>) {
    // Snapshot what the run needs, and put the user's message into history (that is when the turn starts).
    let (dir, claude_id, started, rules, model, agent) = {
        let mut st = shared.state.lock().unwrap();
        let Some(s) = st.sessions.get_mut(sid) else { return };
        if s.title.is_none() {
            s.title = Some(short_title(&p.text));
        }
        s.updated = now_ms();
        s.messages.push(json!({
            "id": p.id, "type": "user", "text": p.text, "time": {"created": now_ms()},
        }));
        let out = (
            s.directory.clone(),
            s.claude_id.clone(),
            s.started,
            s.permissions.clone(),
            s.model.clone(),
            s.agent.clone(),
        );
        shared.save(&st);
        out
    };
    let f = fence_for(&agent, &rules);
    let (stdin_text, stream_in) = stdin_for(&p.text, &p.files);
    let mut resume = started;
    let mut attempt = 0;
    let outcome = loop {
        attempt += 1;
        let mut cmd = Command::new(&shared.command);
        cmd.arg("-p").arg("--output-format").arg("stream-json").arg("--verbose");
        if stream_in {
            cmd.arg("--input-format").arg("stream-json");
        }
        if resume {
            cmd.arg("--resume").arg(&claude_id);
        } else {
            cmd.arg("--session-id").arg(&claude_id);
        }
        model_args(model.as_ref(), &mut cmd);
        fence_args(&f, &mut cmd);
        if !p.compact {
            // Only the fixed `/compact` prompt may use a slash command.
            cmd.arg("--disable-slash-commands");
        }
        child_env(&mut cmd);
        cmd.current_dir(&dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let o = match run_once(shared, sid, cmd, &stdin_text, stop).await {
            Some(o) => o,
            // Stopped for running too long: already reported.
            None => return,
        };
        // The saved state and claude's own disagree (a restart during a first turn, or a first turn that never got
        // saved): try the other way once.
        let err = o.error.as_deref().unwrap_or("").to_lowercase();
        if attempt == 1 && o.outcome == "failed" && !resume && err.contains("already in use") {
            resume = true;
            continue;
        }
        if attempt == 1 && o.outcome == "failed" && resume && err.contains("no conversation found") {
            resume = false;
            continue;
        }
        break o;
    };
    if outcome.outcome != "failed" || !outcome.error.as_deref().is_some_and(|e| e.starts_with("cannot run")) {
        mark_started(shared, sid, resume || outcome.outcome == "succeeded");
    }
    push_idle(shared, sid, outcome);
}

/// Ask a run to end: SIGTERM first (Claude Code then stops the commands it started, which live in their own
/// sessions and would survive a SIGKILL), SIGKILL after a few seconds.
async fn stop_child(child: &mut tokio::process::Child) {
    if let Some(pid) = child.id() {
        let _ = Command::new("kill")
            .arg("-TERM")
            .arg(pid.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        if tokio::time::timeout(Duration::from_secs(5), child.wait()).await.is_ok() {
            return;
        }
    }
    let _ = child.kill().await;
}

/// One `claude` run. `None` when it was stopped for running too long (the idle message is already written).
async fn run_once(
    shared: &Arc<Shared>,
    sid: &str,
    mut cmd: Command,
    stdin_text: &str,
    stop: &Arc<Notify>,
) -> Option<Outcome> {
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            // Not the command's path: this text can reach a chat.
            return Some(Outcome {
                outcome: "failed",
                error: Some(format!("cannot run the claude command ({:?})", e.kind())),
            });
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        // Off to the side, so a `claude` that never reads its input can't hold the turn past stop or the time cap.
        let text = stdin_text.to_string();
        tokio::spawn(async move {
            let _ = stdin.write_all(text.as_bytes()).await;
            // Dropping closes it: the run ends after this one prompt.
        });
    }
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let err_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(e) = stderr {
            let _ = e.take(8192).read_to_end(&mut buf).await;
        }
        String::from_utf8_lossy(&buf).into_owned()
    });
    let read = read_stream(shared, sid, stdout);
    let r = tokio::select! {
        r = read => Some(r),
        _ = stop.notified() => None,
        _ = tokio::time::sleep(MAX_TURN) => {
            stop_child(&mut child).await;
            mark_started(shared, sid, true);
            push_idle(shared, sid, Outcome { outcome: "failed", error: Some("the turn ran too long and was stopped".into()) });
            return None;
        }
    };
    Some(match r {
        None => {
            stop_child(&mut child).await;
            Outcome {
                outcome: "interrupted",
                error: None,
            }
        }
        Some(result) => {
            let status = child.wait().await.ok();
            let stderr = err_task.await.unwrap_or_default();
            match result {
                Some(o) => o,
                None if status.is_some_and(|s| s.success()) => Outcome {
                    outcome: "succeeded",
                    error: None,
                },
                None => Outcome {
                    outcome: "failed",
                    error: Some(if stderr.trim().is_empty() {
                        "claude exited without a result".into()
                    } else {
                        clean_err(&stderr)
                    }),
                },
            }
        }
    })
}

fn mark_started(shared: &Shared, sid: &str, started: bool) {
    let mut st = shared.state.lock().unwrap();
    if let Some(s) = st.sessions.get_mut(sid) {
        s.started = started;
        shared.save(&st);
    }
}

fn push_idle(shared: &Shared, sid: &str, o: Outcome) {
    let mid = {
        let mut st = shared.state.lock().unwrap();
        Shared::next_id(&mut st, "msg")
    };
    let mut m = json!({
        "id": mid,
        "type": "idle", "outcome": o.outcome, "time": {"created": now_ms()},
    });
    if let Some(e) = o.error {
        m["error"] = json!({"message": e});
    }
    push_message(shared, sid, m);
}

fn tool_part(block: &Value) -> Value {
    let name = block["name"].as_str().unwrap_or("tool").to_lowercase();
    let input = &block["input"];
    let mut inp = serde_json::Map::new();
    for (from, to) in [("file_path", "path"), ("path", "path"), ("pattern", "pattern")] {
        if let Some(v) = input.get(from).and_then(Value::as_str) {
            inp.insert(to.into(), json!(v));
        }
    }
    json!({"type": "tool", "id": block["id"], "name": name, "state": {"status": "completed", "input": inp}})
}

/// Read `claude`'s stream-json output until it ends. `Some(outcome)` once a `result` event arrived.
async fn read_stream(shared: &Arc<Shared>, sid: &str, stdout: Option<tokio::process::ChildStdout>) -> Option<Outcome> {
    let stdout = stdout?;
    let mut lines = tokio::io::BufReader::new(stdout);
    let mut last_assistant: Option<String> = None;
    let mut line = String::new();
    loop {
        line.clear();
        // A line is one JSON event; never keep more than 8 MB of one.
        let n = (&mut lines).take(8 << 20).read_line_lossy(&mut line).await.ok()?;
        if n == 0 {
            return None;
        }
        let Ok(ev) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        match ev["type"].as_str() {
            Some("assistant") => {
                let msg = &ev["message"];
                let content: Vec<Value> = msg["content"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|b| match b["type"].as_str() {
                                Some("text") => Some(json!({"type": "text", "text": b["text"]})),
                                Some("tool_use") => Some(tool_part(b)),
                                _ => None,
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if content.is_empty() {
                    continue;
                }
                let u = &msg["usage"];
                let num = |k: &str| u[k].as_f64().unwrap_or(0.0);
                let mid = {
                    let mut st = shared.state.lock().unwrap();
                    Shared::next_id(&mut st, "msg")
                };
                let model = msg["model"].as_str().unwrap_or("claude");
                push_message(
                    shared,
                    sid,
                    json!({
                        "id": mid, "type": "assistant", "content": content, "time": {"created": now_ms()},
                        "model": {"id": model, "providerID": PROVIDER},
                        "tokens": {
                            "input": num("input_tokens"), "output": num("output_tokens"), "reasoning": 0,
                            "cache": {"read": num("cache_read_input_tokens"), "write": num("cache_creation_input_tokens")},
                        },
                    }),
                );
                last_assistant = Some(mid);
            }
            Some("result") => {
                if let (Some(mid), Some(cost)) = (&last_assistant, ev["total_cost_usd"].as_f64()) {
                    let mut st = shared.state.lock().unwrap();
                    if let Some(m) = st
                        .sessions
                        .get_mut(sid)
                        .and_then(|s| s.messages.iter_mut().rev().find(|m| m["id"] == *mid))
                    {
                        m["cost"] = json!(cost);
                    }
                    shared.save(&st);
                }
                if ev["is_error"].as_bool().unwrap_or(false) || ev["subtype"].as_str().is_some_and(|s| s != "success") {
                    let why = ev["result"].as_str().or(ev["subtype"].as_str()).unwrap_or("error");
                    return Some(Outcome {
                        outcome: "failed",
                        error: Some(clean_err(why)),
                    });
                }
                // A turn that answered with nothing in an assistant event still has its text here.
                if last_assistant.is_none()
                    && let Some(t) = ev["result"].as_str().filter(|t| !t.trim().is_empty())
                {
                    let mid = {
                        let mut st = shared.state.lock().unwrap();
                        Shared::next_id(&mut st, "msg")
                    };
                    push_message(
                        shared,
                        sid,
                        json!({"id": mid, "type": "assistant", "content": [{"type": "text", "text": t}],
                               "time": {"created": now_ms()}}),
                    );
                }
                return Some(Outcome {
                    outcome: "succeeded",
                    error: None,
                });
            }
            _ => {}
        }
    }
}

/// `read_line` for a `Take`, tolerant of invalid UTF-8.
trait ReadLineLossy {
    async fn read_line_lossy(&mut self, out: &mut String) -> std::io::Result<usize>;
}

impl<R: tokio::io::AsyncBufRead + Unpin> ReadLineLossy for tokio::io::Take<&mut R> {
    async fn read_line_lossy(&mut self, out: &mut String) -> std::io::Result<usize> {
        use tokio::io::AsyncBufReadExt;
        let mut buf = Vec::new();
        let n = self.read_until(b'\n', &mut buf).await?;
        out.push_str(&String::from_utf8_lossy(&buf));
        Ok(n)
    }
}

/// One stateless run with no tools (`session` None), or a throwaway fork of the session's context.
async fn generate(
    shared: &Arc<Shared>,
    session: Option<&str>,
    prompt: &str,
    model: Option<&str>,
    effort: Option<&str>,
) -> (u16, Value) {
    let mut cmd = Command::new(&shared.command);
    cmd.arg("-p").arg("--output-format").arg("json");
    let mut cwd = std::env::temp_dir();
    let mut model_v = model.map(|m| json!({"id": m, "variant": effort}));
    if let Some(sid) = session {
        let st = shared.state.lock().unwrap();
        let Some(s) = st.sessions.get(sid) else {
            return err(404, "NotFound", "no such session");
        };
        cwd = PathBuf::from(&s.directory);
        model_v = s.model.clone();
        if s.started {
            cmd.arg("--resume").arg(&s.claude_id).arg("--fork-session");
        }
    }
    model_args(model_v.as_ref(), &mut cmd);
    // No tools, no settings: one model call. A fork is not saved.
    fence_args(&Fence::default(), &mut cmd);
    cmd.arg("--disable-slash-commands");
    cmd.arg("--no-session-persistence");
    child_env(&mut cmd);
    cmd.current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let Ok(mut child) = cmd.spawn() else {
        return err(500, "Error", "cannot run the claude command");
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(prompt.as_bytes()).await;
    }
    let out = match tokio::time::timeout(Duration::from_secs(600), child.wait_with_output()).await {
        Ok(Ok(o)) => o,
        _ => return err(500, "Error", "the claude command failed or timed out"),
    };
    let text: Value = serde_json::from_slice(&out.stdout[..out.stdout.len().min(1 << 20)]).unwrap_or(Value::Null);
    match text["result"].as_str() {
        Some(t) if !text["is_error"].as_bool().unwrap_or(false) => (200, json!({"data": {"text": t}})),
        _ => err(
            500,
            "Error",
            &clean_err(&String::from_utf8_lossy(&out.stderr))
                .chars()
                .take(200)
                .collect::<String>(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{BuildLevel, build_permissions, default_permissions};

    #[test]
    fn plan_rules_offer_only_reading_and_searching() {
        let f = fence(&default_permissions());
        assert_eq!(f.tools, ["Read", "Grep", "Glob", "TodoWrite"]);
        for t in [
            "Edit",
            "Write",
            "MultiEdit",
            "NotebookEdit",
            "Bash",
            "Task",
            "WebFetch",
            "WebSearch",
        ] {
            assert!(f.disallowed.iter().any(|d| d == t), "{t} must be refused");
        }
        assert!(f.disallowed.contains(&"Read(**/*.env)".to_string()));
        assert!(f.disallowed.contains(&"Read(**/*id_rsa*)".to_string()));
        assert!(f.add_dirs.is_empty());
    }

    #[test]
    fn edit_level_edits_but_never_runs_commands_or_touches_dot_files() {
        let f = fence(&build_permissions(BuildLevel::Edits, &[]));
        assert!(f.tools.contains(&"Edit".to_string()) && f.tools.contains(&"Write".to_string()));
        assert!(!f.tools.contains(&"Bash".to_string()));
        assert!(f.disallowed.contains(&"Bash".to_string()));
        assert!(f.disallowed.contains(&"Edit(**/.*)".to_string()));
        assert!(f.disallowed.contains(&"Write(**/.*/**)".to_string()));
        assert!(f.disallowed.contains(&"Edit(**/opencode.json)".to_string()));
    }

    #[test]
    fn full_level_has_shell_and_external_dirs_become_add_dir() {
        let dir = PathBuf::from("/srv/work");
        let f = fence(&build_permissions(BuildLevel::Full, std::slice::from_ref(&dir)));
        assert!(f.tools.contains(&"Bash".to_string()));
        assert_eq!(f.add_dirs, ["/srv/work"]);
        assert!(!f.disallowed.contains(&"Bash".to_string()));
        // Subagents and the web stay off in every mode.
        assert!(f.disallowed.contains(&"Task".to_string()));
        assert!(f.disallowed.contains(&"WebFetch".to_string()));
    }

    #[test]
    fn unknown_or_empty_rules_offer_nothing() {
        let f = fence(&[]);
        assert!(f.tools.is_empty());
        let deny_all = vec![PermissionRule {
            action: "*".into(),
            resource: "*".into(),
            effect: "deny".into(),
        }];
        assert!(fence(&deny_all).tools.is_empty());
    }

    #[test]
    fn external_directory_wildcards_and_relative_paths_are_not_added() {
        let rules = vec![
            PermissionRule {
                action: "external_directory".into(),
                resource: "/a/*/b".into(),
                effect: "allow".into(),
            },
            PermissionRule {
                action: "external_directory".into(),
                resource: "../x".into(),
                effect: "allow".into(),
            },
            PermissionRule {
                action: "external_directory".into(),
                resource: "/ok/dir/*".into(),
                effect: "allow".into(),
            },
        ];
        assert_eq!(fence(&rules).add_dirs, ["/ok/dir"]);
    }

    /// A stand-in for `claude`: records its arguments and stdin, answers with stream-json.
    fn fake_claude(dir: &Path, body: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("claude");
        let script = format!(
            "#!/bin/sh\n[ \"$1\" = --version ] && {{ echo 'fake 1.0'; exit 0; }}\nprintf '%s\\n' \"$@\" >> '{d}/args'\ncat > '{d}/stdin'\n{body}\n",
            d = dir.display()
        );
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }

    const ANSWER: &str = r#"echo '{"type":"system","subtype":"init"}'
echo '{"type":"assistant","message":{"model":"claude-sonnet-x","content":[{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"a.rs"}}],"usage":{"input_tokens":3,"output_tokens":4}}}'
echo '{"type":"assistant","message":{"model":"claude-sonnet-x","content":[{"type":"text","text":"All good."}],"usage":{"input_tokens":5,"output_tokens":6}}}'
echo '{"type":"result","subtype":"success","is_error":false,"result":"All good.","total_cost_usd":0.25}'"#;

    async fn client_for(script: &str, dir: &Path) -> crate::opencode::Client {
        let svc = start(script, "plan", &dir.join("state")).await.unwrap();
        let cfg = "[telegram]\nallowed_user_id = 1\n[opencode]\nproject_dir = \"/tmp\"\n";
        struct E;
        impl crate::config::CredentialSource for E {
            fn env(&self, key: &str) -> Option<String> {
                match key {
                    crate::config::BOT_TOKEN_ENV => Some("1:a".into()),
                    "HOME" => Some("/home/nobody".into()),
                    _ => None,
                }
            }
        }
        let mut c = crate::config::Config::parse(cfg, &E).unwrap();
        c.opencode.url = svc.url;
        c.opencode.password = Some(svc.password);
        crate::opencode::Client::new(&c.opencode).unwrap()
    }

    #[tokio::test]
    async fn a_prompt_runs_claude_inside_the_fence_and_the_turn_is_read_back_like_opencodes() {
        let tmp = tempfile::tempdir().unwrap();
        let script = fake_claude(tmp.path(), ANSWER);
        let oc = client_for(&script, tmp.path()).await;
        let work = tmp.path().to_string_lossy().into_owned();
        let rules = default_permissions();
        let s = oc
            .create_session(&work, "ses_1", "plan", None, &rules, 7)
            .await
            .unwrap();
        assert_eq!(s.agent.as_deref(), Some("plan"));
        // The same ID again is the same session.
        assert_eq!(
            oc.create_session(&work, "ses_1", "build", None, &[], 7)
                .await
                .unwrap()
                .agent
                .as_deref(),
            Some("plan")
        );
        assert!(oc.get_message("ses_1", "msg_a").await.unwrap().is_none());
        oc.prompt("ses_1", "msg_a", "what is here?", &[]).await.unwrap();
        // Submitting the same message again changes nothing.
        oc.prompt("ses_1", "msg_a", "what is here?", &[]).await.unwrap();
        oc.wait_idle("ses_1", Duration::from_secs(20)).await.unwrap();
        let after = oc.messages_after("ses_1", "msg_a").await.unwrap().unwrap();
        let r = crate::opencode::turn_result(&after).unwrap();
        assert_eq!((r.outcome.as_str(), r.text.as_str()), ("succeeded", "All good."));
        let assistants = oc.messages_since("ses_1", 0.0).await.unwrap();
        assert_eq!(assistants.len(), 2);
        assert_eq!(assistants[0].cost, Some(0.25));
        assert_eq!(assistants[0].tokens.unwrap().output, 6.0);

        let args = std::fs::read_to_string(tmp.path().join("args")).unwrap();
        let args: Vec<&str> = args.lines().collect();
        let after_flag = |f: &str| args[args.iter().position(|a| *a == f).unwrap() + 1].to_string();
        assert_eq!(after_flag("--tools"), "Read,Grep,Glob,TodoWrite");
        assert_eq!(after_flag("--permission-mode"), "dontAsk");
        assert!(after_flag("--disallowedTools").contains("Bash"));
        assert_eq!(after_flag("--setting-sources"), "");
        assert!(args.contains(&"--strict-mcp-config"));
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("stdin")).unwrap(),
            "what is here?"
        );
        // The second turn resumes the same Claude conversation.
        let first_id = after_flag("--session-id");
        oc.prompt("ses_1", "msg_b", "and now?", &[]).await.unwrap();
        oc.wait_idle("ses_1", Duration::from_secs(20)).await.unwrap();
        let args = std::fs::read_to_string(tmp.path().join("args")).unwrap();
        assert!(args.lines().any(|l| l == first_id));
        assert!(args.lines().any(|l| l == "--resume"));
    }

    #[tokio::test]
    async fn rules_changed_after_creation_are_what_the_next_run_uses() {
        let tmp = tempfile::tempdir().unwrap();
        let script = fake_claude(tmp.path(), ANSWER);
        let oc = client_for(&script, tmp.path()).await;
        let work = tmp.path().to_string_lossy().into_owned();
        oc.create_session(&work, "ses_2", "plan", None, &default_permissions(), 7)
            .await
            .unwrap();
        oc.set_permissions("ses_2", &build_permissions(BuildLevel::Edits, &[]))
            .await
            .unwrap();
        oc.set_agent("ses_2", "build").await.unwrap();
        let info = oc.get_session("ses_2").await.unwrap();
        assert_eq!(info.agent.as_deref(), Some("build"));
        oc.prompt("ses_2", "msg_c", "edit it", &[]).await.unwrap();
        oc.wait_idle("ses_2", Duration::from_secs(20)).await.unwrap();
        let args = std::fs::read_to_string(tmp.path().join("args")).unwrap();
        assert!(
            args.lines()
                .any(|l| l == "Read,Grep,Glob,TodoWrite,Edit,Write,MultiEdit,NotebookEdit")
        );
        assert!(
            !args
                .lines()
                .any(|l| l.split(',').any(|t| t == "Bash") && !l.contains("Edit("))
        );
    }

    #[tokio::test]
    async fn a_failing_run_is_a_failed_turn_and_an_interrupt_stops_a_running_one() {
        let tmp = tempfile::tempdir().unwrap();
        let script = fake_claude(tmp.path(), "echo 'login needed' >&2; exit 1");
        let oc = client_for(&script, tmp.path()).await;
        let work = tmp.path().to_string_lossy().into_owned();
        oc.create_session(&work, "ses_3", "plan", None, &default_permissions(), 7)
            .await
            .unwrap();
        oc.prompt("ses_3", "msg_d", "hi", &[]).await.unwrap();
        oc.wait_idle("ses_3", Duration::from_secs(20)).await.unwrap();
        let after = oc.messages_after("ses_3", "msg_d").await.unwrap().unwrap();
        let r = crate::opencode::turn_result(&after).unwrap();
        assert_eq!(r.outcome, "failed");
        assert_eq!(r.error.as_deref(), Some("login needed"));

        let tmp2 = tempfile::tempdir().unwrap();
        let script = fake_claude(tmp2.path(), "sleep 60");
        let oc = client_for(&script, tmp2.path()).await;
        oc.create_session(&work, "ses_4", "plan", None, &default_permissions(), 7)
            .await
            .unwrap();
        oc.prompt("ses_4", "msg_e", "hi", &[]).await.unwrap();
        for _ in 0..100 {
            if oc.is_running("ses_4").await.unwrap() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(oc.is_running("ses_4").await.unwrap());
        assert!(oc.interrupt("ses_4").await.unwrap());
        oc.wait_idle("ses_4", Duration::from_secs(20)).await.unwrap();
        let after = oc.messages_after("ses_4", "msg_e").await.unwrap().unwrap();
        assert_eq!(crate::opencode::turn_result(&after).unwrap().outcome, "interrupted");
        assert!(!oc.interrupt("ses_4").await.unwrap());
    }

    #[tokio::test]
    async fn attachments_go_inline_and_files_by_path_are_dropped() {
        let tmp = tempfile::tempdir().unwrap();
        let script = fake_claude(tmp.path(), ANSWER);
        let oc = client_for(&script, tmp.path()).await;
        let work = tmp.path().to_string_lossy().into_owned();
        oc.create_session(&work, "ses_5", "plan", None, &default_permissions(), 7)
            .await
            .unwrap();
        let files = vec![
            json!({"uri": "data:text/plain;base64,aGVsbG8=", "name": "n.txt"}),
            json!({"uri": "file:///etc/passwd", "name": "p"}),
        ];
        oc.prompt("ses_5", "msg_f", "look", &files).await.unwrap();
        oc.wait_idle("ses_5", Duration::from_secs(20)).await.unwrap();
        let stdin = std::fs::read_to_string(tmp.path().join("stdin")).unwrap();
        assert!(stdin.contains("hello") && stdin.contains("n.txt"));
        assert!(!stdin.contains("passwd"));
    }

    #[tokio::test]
    async fn the_service_refuses_calls_without_its_password_and_cannot_revert() {
        let tmp = tempfile::tempdir().unwrap();
        let script = fake_claude(tmp.path(), ANSWER);
        let svc = start(&script, "plan", &tmp.path().join("state")).await.unwrap();
        let http = reqwest::Client::new();
        let r = http.get(format!("{}/api/agent", svc.url)).send().await.unwrap();
        assert_eq!(r.status(), 401);
        let r = http
            .get(format!("{}/api/agent", svc.url))
            .basic_auth("opencode", Some("wrong"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 401);
        let r = http
            .post(format!("{}/api/session/x/revert/stage", svc.url))
            .basic_auth("opencode", Some(svc.password.expose()))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 501);
    }

    #[tokio::test]
    async fn sessions_survive_a_restart_and_an_unfinished_turn_is_closed_as_failed() {
        let tmp = tempfile::tempdir().unwrap();
        let script = fake_claude(tmp.path(), ANSWER);
        let state = tmp.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let saved = json!({"sessions": {"ses_6": {
            "id": "ses_6", "claude_id": new_uuid(), "title": "t", "directory": "/tmp", "agent": "plan",
            "model": null, "permissions": [], "metadata": null, "archived": false, "created": 1.0, "updated": 1.0,
            "started": true, "messages": [{"id": "msg_g", "type": "user", "text": "x", "time": {"created": 1.0}}],
        }}});
        std::fs::write(state.join("sessions.json"), saved.to_string()).unwrap();
        let oc = client_for(&script, tmp.path()).await;
        let after = oc.messages_after("ses_6", "msg_g").await.unwrap().unwrap();
        assert_eq!(crate::opencode::turn_result(&after).unwrap().outcome, "failed");
    }

    #[tokio::test]
    async fn a_stateless_generation_runs_with_no_tools() {
        let tmp = tempfile::tempdir().unwrap();
        let script = fake_claude(
            tmp.path(),
            r#"echo '{"type":"result","is_error":false,"result":"pong"}'"#,
        );
        let oc = client_for(&script, tmp.path()).await;
        let model = crate::config::ModelRef {
            provider_id: PROVIDER.into(),
            id: "haiku".into(),
            variant: None,
        };
        let t = oc.generate_text(&model, "ping", Duration::from_secs(20)).await.unwrap();
        assert_eq!(t, "pong");
        let args = std::fs::read_to_string(tmp.path().join("args")).unwrap();
        let args: Vec<&str> = args.lines().collect();
        assert_eq!(args[args.iter().position(|a| *a == "--tools").unwrap() + 1], "");
        assert!(args.contains(&"haiku"));
        assert_eq!(std::fs::read_to_string(tmp.path().join("stdin")).unwrap(), "ping");
    }

    #[test]
    fn middle_stars_also_match_across_folders_like_opencodes() {
        let f = fence(&default_permissions());
        assert!(
            f.disallowed
                .contains(&"Read(**/*service-account*/**/*.json)".to_string())
        );
        // Every default read deny keeps its plain form too.
        assert!(f.disallowed.contains(&"Read(**/*service-account*.json)".to_string()));
        assert!(f.disallowed.contains(&"Read(**/*.pem)".to_string()));
    }

    #[test]
    fn only_a_build_agent_keeps_write_tools() {
        let rules = build_permissions(BuildLevel::Full, &[]);
        let plan = fence_for("plan", &rules);
        assert_eq!(plan.tools, ["Read", "Grep", "Glob", "TodoWrite"]);
        assert!(plan.disallowed.contains(&"Bash".to_string()));
        assert!(fence_for("build", &rules).tools.contains(&"Bash".to_string()));
    }

    #[test]
    fn percent_decoding_never_panics_on_odd_input() {
        assert_eq!(pct_decode("/a%20b%C3%A9"), "/a bé");
        assert_eq!(pct_decode("/%aé"), "/%aé");
        assert_eq!(pct_decode("/%"), "/%");
        assert_eq!(pct_decode("/%4"), "/%4");
    }

    #[tokio::test]
    async fn every_run_is_confined_to_the_project_and_slash_commands_are_off() {
        let tmp = tempfile::tempdir().unwrap();
        let script = fake_claude(tmp.path(), ANSWER);
        let oc = client_for(&script, tmp.path()).await;
        let work = tmp.path().to_string_lossy().into_owned();
        oc.create_session(&work, "ses_7", "plan", None, &default_permissions(), 7)
            .await
            .unwrap();
        oc.prompt("ses_7", "msg_h", "hi", &[]).await.unwrap();
        oc.wait_idle("ses_7", Duration::from_secs(20)).await.unwrap();
        let args = std::fs::read_to_string(tmp.path().join("args")).unwrap();
        assert!(args.lines().any(|l| l == "--restricted"));
        assert!(args.lines().any(|l| l == "--disable-slash-commands"));
        // Compacting is the one run that may use a slash command, and its text is fixed.
        std::fs::remove_file(tmp.path().join("args")).unwrap();
        oc.compact("ses_7", "msg_i").await.unwrap();
        oc.wait_idle("ses_7", Duration::from_secs(20)).await.unwrap();
        let args = std::fs::read_to_string(tmp.path().join("args")).unwrap();
        assert!(args.lines().any(|l| l == "--restricted"));
        assert!(!args.lines().any(|l| l == "--disable-slash-commands"));
        assert_eq!(std::fs::read_to_string(tmp.path().join("stdin")).unwrap(), "/compact");
    }

    #[tokio::test]
    async fn a_stop_asks_the_run_to_end_first_so_it_can_clean_up() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("terminated");
        let script = fake_claude(
            tmp.path(),
            &format!("trap 'touch {}; exit 0' TERM\nsleep 60 &\nwait", marker.display()),
        );
        let oc = client_for(&script, tmp.path()).await;
        let work = tmp.path().to_string_lossy().into_owned();
        oc.create_session(&work, "ses_8", "plan", None, &default_permissions(), 7)
            .await
            .unwrap();
        oc.prompt("ses_8", "msg_j", "hi", &[]).await.unwrap();
        for _ in 0..100 {
            if oc.is_running("ses_8").await.unwrap() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(oc.interrupt("ses_8").await.unwrap());
        oc.wait_idle("ses_8", Duration::from_secs(20)).await.unwrap();
        assert!(marker.exists(), "the run was killed without being asked to end");
    }

    #[tokio::test]
    async fn a_session_whose_state_and_claudes_disagree_recovers_once() {
        let tmp = tempfile::tempdir().unwrap();
        // First call with --session-id says it is in use; the retry with --resume works.
        let body = format!(
            "if grep -q -- '--session-id' {d}/args_now 2>/dev/null; then :; fi\nfor a in \"$@\"; do [ \"$a\" = --session-id ] && {{ echo 'Error: Session ID x is already in use' >&2; exit 1; }}; done\n{ANSWER}",
            d = tmp.path().display()
        );
        let script = fake_claude(tmp.path(), &body);
        let oc = client_for(&script, tmp.path()).await;
        let work = tmp.path().to_string_lossy().into_owned();
        oc.create_session(&work, "ses_9", "plan", None, &default_permissions(), 7)
            .await
            .unwrap();
        oc.prompt("ses_9", "msg_k", "hi", &[]).await.unwrap();
        oc.wait_idle("ses_9", Duration::from_secs(20)).await.unwrap();
        let after = oc.messages_after("ses_9", "msg_k").await.unwrap().unwrap();
        assert_eq!(crate::opencode::turn_result(&after).unwrap().outcome, "succeeded");
    }

    #[tokio::test]
    async fn errors_shown_in_chats_carry_no_absolute_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let script = fake_claude(
            tmp.path(),
            "echo 'cannot open /home/someone/.claude/x.json' >&2; exit 1",
        );
        let oc = client_for(&script, tmp.path()).await;
        let work = tmp.path().to_string_lossy().into_owned();
        oc.create_session(&work, "ses_10", "plan", None, &default_permissions(), 7)
            .await
            .unwrap();
        oc.prompt("ses_10", "msg_l", "hi", &[]).await.unwrap();
        oc.wait_idle("ses_10", Duration::from_secs(20)).await.unwrap();
        let after = oc.messages_after("ses_10", "msg_l").await.unwrap().unwrap();
        let e = crate::opencode::turn_result(&after).unwrap().error.unwrap();
        assert!(!e.contains("/home/someone"), "{e}");

        // A command that starts fine and then disappears.
        let tmp3 = tempfile::tempdir().unwrap();
        let gone = fake_claude(tmp3.path(), ANSWER);
        let oc = client_for(&gone, tmp3.path()).await;
        std::fs::remove_file(&gone).unwrap();
        oc.create_session(&work, "ses_11", "plan", None, &default_permissions(), 7)
            .await
            .unwrap();
        oc.prompt("ses_11", "msg_m", "hi", &[]).await.unwrap();
        oc.wait_idle("ses_11", Duration::from_secs(20)).await.unwrap();
        let after = oc.messages_after("ses_11", "msg_m").await.unwrap().unwrap();
        let e = crate::opencode::turn_result(&after).unwrap().error.unwrap();
        assert!(
            e.starts_with("cannot run the claude command") && !e.contains(tmp3.path().to_str().unwrap()),
            "{e}"
        );
    }

    #[tokio::test]
    async fn a_call_without_the_password_never_gets_its_body_read() {
        let tmp = tempfile::tempdir().unwrap();
        let script = fake_claude(tmp.path(), ANSWER);
        let svc = start(&script, "plan", &tmp.path().join("state")).await.unwrap();
        // A huge announced body with none sent: answered at once, not waited for.
        let addr = svc.url.trim_start_matches("http://").to_string();
        let mut sock = tokio::net::TcpStream::connect(&addr).await.unwrap();
        sock.write_all(b"POST /api/session HTTP/1.1\r\nContent-Length: 50000000\r\n\r\n")
            .await
            .unwrap();
        let mut out = String::new();
        tokio::time::timeout(Duration::from_secs(5), sock.read_to_string(&mut out))
            .await
            .expect("must answer without the body")
            .unwrap();
        assert!(out.starts_with("HTTP/1.1 401"), "{out}");
    }

    #[tokio::test]
    async fn starting_without_a_working_claude_command_fails_with_a_hint() {
        let tmp = tempfile::tempdir().unwrap();
        let e = start("/nonexistent/claude", "plan", &tmp.path().join("state"))
            .await
            .err()
            .expect("must refuse to start")
            .to_string();
        assert!(e.contains("opencode.claude_command") && e.contains("PATH"), "{e}");
    }

    #[test]
    fn a_title_holds_only_the_persons_words_never_the_bridges_note() {
        let note =
            "\n\n[Note from the Telegram bridge: besides the project folder, you may only read inside these folders.]";
        assert_eq!(short_title(&format!("what is this repo{note}")), "what is this repo");
        assert_eq!(short_title("  two\nlines   here "), "two lines here");
        assert_eq!(short_title(note), "");
        assert_eq!(short_title(&"x".repeat(100)).len(), 60);
    }

    #[test]
    fn uuid_shape() {
        let u = new_uuid();
        assert_eq!(u.len(), 36);
        assert_eq!(&u[14..15], "4");
    }
}
