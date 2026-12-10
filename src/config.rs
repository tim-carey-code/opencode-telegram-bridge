//! Configuration loading.
//!
//! Non-secret settings live in a TOML file. The Telegram bot token and the
//! OpenCode password are read separately, from systemd credentials, environment
//! variables, or files named in the config, and are wrapped in [`Secret`] so
//! they never end up in logs or error messages.

use std::fmt;
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::opencode::PermissionRule;

/// Name of the systemd credential (or file in `$CREDENTIALS_DIRECTORY`) holding the bot token.
pub const BOT_TOKEN_CREDENTIAL: &str = "telegram-bot-token";
/// Name of the systemd credential holding the OpenCode server password.
pub const OPENCODE_PASSWORD_CREDENTIAL: &str = "opencode-password";
/// Environment variable fallback for the bot token.
pub const BOT_TOKEN_ENV: &str = "OPENCODE_TELEGRAM_BOT_TOKEN";
/// Environment variable fallback for the OpenCode password (the same name the OpenCode CLI uses).
pub const OPENCODE_PASSWORD_ENV: &str = "OPENCODE_PASSWORD";

/// A credential that redacts itself in `Debug` and `Display`.
#[derive(Clone)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

// Compares the values, never printing them. Used to refuse a person's OpenCode password that equals another's.
impl PartialEq for Secret {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl Eq for Secret {}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    telegram: TelegramFile,
    opencode: OpenCodeFile,
    #[serde(default)]
    storage: StorageFile,
    #[serde(default)]
    digest: DigestFile,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct DigestFile {
    /// `HH:MM` local to `utc_offset_minutes`. Absent: no digest.
    time: Option<String>,
    /// Minutes east of UTC, for example 60 for UTC+1 or -300 for UTC-5. A fixed offset: it does not follow daylight saving.
    #[serde(default)]
    utc_offset_minutes: i32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TelegramFile {
    /// The owner. Optional when `[[telegram.users]]` has an entry with `role = "owner"`.
    allowed_user_id: Option<i64>,
    #[serde(default = "default_api_base")]
    api_base: String,
    #[serde(default = "default_poll_timeout")]
    poll_timeout_secs: u64,
    token_file: Option<PathBuf>,
    /// Group chats (negative IDs) where the allowed user may also use the bot.
    #[serde(default)]
    allowed_chat_ids: Vec<i64>,
    /// The people who may use the bot: one owner, plus admins limited to one project each.
    #[serde(default)]
    users: Vec<UserFile>,
    /// How the bot names the owner to admins ("ask Tim"). Else the owner entry's `name`, else "the owner".
    owner_name: Option<String>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Role {
    Owner,
    Admin,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UserFile {
    id: i64,
    #[serde(default)]
    name: String,
    role: Role,
    /// For admins: a name for their project (default: the folder's name).
    project: Option<String>,
    /// For admins: their own copy of the project, the folder their container mounts. Never one of the owner's folders.
    project_dir: Option<PathBuf>,
    /// For admins: their own OpenCode, running in their container, published on a loopback port of its own.
    opencode_url: Option<String>,
    /// For admins: the file holding their OpenCode's password (else the systemd credential
    /// `opencode-password-<id>`, the environment variable `OPENCODE_PASSWORD_<id>`, or
    /// `credentials/opencode-password-<id>` next to the config file).
    opencode_password_file: Option<PathBuf>,
    /// For admins: the name of their container (and of its systemd service), used in messages and by `doctor`.
    container: Option<String>,
    /// Providers whose models the guest may use. Required: API-key providers bill the owner per token,
    /// so the owner must name them on purpose (for example `["claude-agent"]` for a Claude Code login).
    providers: Option<Vec<String>>,
    /// The guest's starting model as `provider/model`; else the owner's, when its provider is allowed.
    model: Option<String>,
    /// What `/mode build` may do in the guest's sessions. Off unless the owner opts in.
    #[serde(default)]
    build: BuildLevel,
    /// Start this person's new sessions in build mode instead of plan (needs `build` other than `none`).
    #[serde(default)]
    start_in_build: bool,
    /// Extra folders this person's build sessions may use besides the project (a worktree folder, say). Needs
    /// `build = "full"`: the dot-path protections of `edits` can't be applied outside the project.
    #[serde(default)]
    external_dirs: Vec<PathBuf>,
}

/// What a session in build mode may do. The owner's sessions always get [`BuildLevel::Full`].
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum BuildLevel {
    /// No build mode: sessions stay on the read-only plan agent.
    #[default]
    None,
    /// Create and edit files inside the project folder, except config and dot folders. No shell.
    Edits,
    /// Edits and shell commands. Shell runs as the service's user and can't be fenced to a folder.
    Full,
}

impl BuildLevel {
    pub fn describe(self) -> &'static str {
        match self {
            BuildLevel::None => "not available",
            BuildLevel::Edits => "file edits inside the project folder, no shell commands",
            BuildLevel::Full => "file edits and shell commands in the project folder",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenCodeFile {
    #[serde(default = "default_opencode_url")]
    url: String,
    #[serde(default = "default_username")]
    username: String,
    password_file: Option<PathBuf>,
    project_dir: PathBuf,
    #[serde(default = "default_agent")]
    agent: String,
    model: Option<ModelFile>,
    #[serde(default = "default_btw")]
    btw_during_turn: bool,
    /// Seconds a running turn may show no progress before the bot says so (0 turns it off).
    #[serde(default = "default_silence_alert")]
    silence_alert_secs: u64,
    /// The owner's new sessions start in build mode (edit and shell) instead of plan. Off by default.
    #[serde(default)]
    owner_starts_in_build: bool,
    /// Extra folders the owner's build sessions may use besides the project folder, such as a git worktree folder.
    #[serde(default)]
    external_dirs: Vec<PathBuf>,
    /// GitHub logins whose issues start the owner's `/spawn #N` session in build mode. Empty (the default): every
    /// issue session starts in plan.
    #[serde(default)]
    build_issues_from: Vec<String>,
    /// Seconds OpenCode may sit idle without reporting a prompt's end before the prompt is failed (0 turns it off).
    #[serde(default = "default_stuck_after")]
    stuck_after_secs: u64,
    /// Seconds a turn runs before the bot shows a live progress message (0 turns it off).
    #[serde(default = "default_progress_after")]
    progress_after_secs: u64,
    /// Delete the bot's "Queued…" notice once the prompt's answer has been delivered.
    #[serde(default = "default_true")]
    delete_acks: bool,
    /// In group chats, an answer longer than this many characters is sent as a short head plus the whole answer as a
    /// file. 0 sends every answer in full, as in private chats.
    #[serde(default = "default_group_reply_max")]
    group_reply_max_chars: usize,
    /// How many sessions may run a turn at the same time (each session still runs one at a time).
    #[serde(default = "default_max_parallel")]
    max_parallel: usize,
    permissions: Option<Vec<PermissionRule>>,
    /// Extra projects for `/project`, by name.
    #[serde(default)]
    projects: std::collections::BTreeMap<String, PathBuf>,
    /// Per project name: the branch pull requests from the PR button go to (default: the repository's default branch).
    #[serde(default)]
    pr_base: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelFile {
    provider_id: String,
    id: String,
    variant: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct StorageFile {
    database: Option<PathBuf>,
}

pub fn default_api_base() -> String {
    "https://api.telegram.org".into()
}
fn default_poll_timeout() -> u64 {
    30
}
/// `opencode` service default port for the latest/dev/beta/next channels (0xC0DE).
fn default_opencode_url() -> String {
    "http://127.0.0.1:49374".into()
}
fn default_username() -> String {
    "opencode".into()
}
fn default_agent() -> String {
    "plan".into()
}
fn default_true() -> bool {
    true
}

fn default_stuck_after() -> u64 {
    600
}

fn default_silence_alert() -> u64 {
    300
}
fn default_progress_after() -> u64 {
    10
}
fn default_group_reply_max() -> usize {
    1500
}

fn default_max_parallel() -> usize {
    3
}

fn default_btw() -> bool {
    true
}

/// The rules applied on top of the agent's own permissions when the bridge
/// creates its session. OpenCode v2.4.6 agents start from "allow everything", so a list of denies
/// would leave session search (reads every project's sessions), automations, session moves,
/// worktree creation, subagents and web tools open. Instead everything is denied, then only the
/// read-only tools are allowed back (OpenCode evaluates the last matching rule). Nobody is at a
/// terminal to answer an `ask`, so nothing is left as `ask`: `.env` files are denied outright.
pub fn default_permissions() -> Vec<PermissionRule> {
    let mut rules = vec![rule("*", "*", "deny")];
    rules.extend(read_only_allows());
    // Restated after the allows so nothing above can reopen them.
    for action in ["edit", "shell", "external_directory", "question", "subagent"] {
        rules.push(rule(action, "*", "deny"));
    }
    rules
}

/// What a read-only session may use: reading, searching and the todo list.
fn read_only_allows() -> Vec<PermissionRule> {
    let mut rules = vec![
        rule("read", "*", "allow"),
        rule("read", "*.env", "deny"),
        rule("read", "*.env.*", "deny"),
        rule("read", "*.env.example", "allow"),
    ];
    // Other files that usually hold credentials (plan mode's `grep` is not covered, see the README).
    for pattern in [
        "*.netrc",
        "*.npmrc",
        "*.pypirc",
        "*.git-credentials",
        "*credentials.json",
        "*credentials",
        "*id_rsa*",
        "*id_ed25519*",
        "*id_ecdsa*",
        "*.pem",
        "*.key",
        "*.p12",
        "*.pfx",
        "*.kdbx",
        "*.cred",
        "*hosts.yml",
        "*service-account*.json",
    ] {
        rules.push(rule("read", pattern, "deny"));
    }
    rules.extend(["grep", "glob", "todowrite"].map(|a| rule(a, "*", "allow")));
    rules
}

fn rule(action: &str, resource: &str, effect: &str) -> PermissionRule {
    PermissionRule {
        action: action.into(),
        resource: resource.into(),
        effect: effect.into(),
    }
}

/// Paths (relative to the project folder) that edits-only build mode may never write. OpenCode loads
/// `.opencode/`, `.claude/`, `.agents/` and `opencode.json[c]` from the project as config, which can run
/// commands (formatters, MCP servers, plugins); `.git/hooks` runs on the owner's next git command.
/// OpenCode's `*` also matches `/`, so `*/.*` covers dot files and folders at any depth.
const PROTECTED: &[&str] = &[
    ".*",
    "*/.*",
    "opencode.json",
    "opencode.jsonc",
    "*/opencode.json",
    "*/opencode.jsonc",
];

/// The session rules for build mode. OpenCode evaluates the agent's rules and then these, last match
/// wins, so they decide every action they name. Nothing outside the project folder (`external_directory`)
/// and no `question` either way: nobody can answer an `ask` from Telegram.
pub fn build_permissions(level: BuildLevel, external_dirs: &[PathBuf]) -> Vec<PermissionRule> {
    if level == BuildLevel::None {
        return default_permissions();
    }
    // Same shape as the plan rules: deny everything, allow back what build needs. Subagents stay denied: they
    // copy their parent's rules when created and never update, so one made in build would outlive `/mode plan`.
    let mut rules = vec![rule("*", "*", "deny")];
    rules.extend(read_only_allows());
    rules.push(rule("edit", "*", "allow"));
    match level {
        BuildLevel::Full => rules.push(rule("shell", "*", "allow")),
        _ => {
            rules.extend(PROTECTED.iter().map(|p| rule("edit", p, "deny")));
            rules.push(rule("shell", "*", "deny"));
        }
    }
    for action in ["external_directory", "question", "subagent"] {
        rules.push(rule(action, "*", "deny"));
    }
    // Folders the owner named in the config (a worktree folder, say), allowed back after the blanket deny.
    for dir in external_dirs {
        let dir = dir.to_string_lossy();
        rules.push(rule("external_directory", &dir, "allow"));
        rules.push(rule("external_directory", &format!("{dir}/*"), "allow"));
    }
    rules
}

#[derive(Debug, Clone)]
pub struct ModelRef {
    pub provider_id: String,
    pub id: String,
    pub variant: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub telegram: TelegramConfig,
    pub opencode: OpenCodeConfig,
    pub database: PathBuf,
    /// Minute of the UTC day at which the owner gets the morning digest; none when it is off.
    pub digest_minute_utc: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct TelegramConfig {
    pub token: Secret,
    /// The owner: full control.
    pub allowed_user_id: i64,
    pub allowed_chat_ids: Vec<i64>,
    /// Guests: their own queue and sessions in one fixed project, no admin commands.
    pub guests: Vec<Guest>,
    pub api_base: String,
    pub poll_timeout_secs: u64,
    /// How admins are told who can change what they may do.
    pub owner_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Guest {
    pub id: i64,
    pub name: String,
    /// Project name and directory (their own copy, mounted in their container); the guest's sessions always live here.
    pub project: (String, PathBuf),
    /// Their own OpenCode, inside their container. Everyone but the owner has one: the owner's OpenCode runs as the
    /// owner, and a shell there can't be fenced to a folder.
    pub opencode: GuestOpenCode,
    /// Providers the guest may use; any other model is refused.
    pub providers: Vec<String>,
    /// Starting model as `provider/model`.
    pub model: Option<String>,
    /// What build mode may do in this guest's sessions.
    pub build: BuildLevel,
    pub start_in_build: bool,
    pub external_dirs: Vec<PathBuf>,
}

/// Where an admin's own OpenCode listens and how to log in to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestOpenCode {
    /// A loopback URL with a port no one else uses.
    pub url: String,
    pub password: Secret,
    /// The container's name, which is also its systemd service's name.
    pub container: String,
}

/// The systemd credential (and file under `credentials/`) holding an admin's OpenCode password.
pub fn guest_password_credential(id: i64) -> String {
    format!("{OPENCODE_PASSWORD_CREDENTIAL}-{id}")
}

#[derive(Debug, Clone)]
pub struct OpenCodeConfig {
    pub url: String,
    pub username: String,
    pub password: Option<Secret>,
    pub project_dir: PathBuf,
    pub agent: String,
    pub model: Option<ModelRef>,
    pub btw_during_turn: bool,
    /// Seconds of silence before an alert; 0 means never.
    pub silence_alert_secs: u64,
    pub stuck_after_secs: u64,
    pub owner_starts_in_build: bool,
    pub external_dirs: Vec<PathBuf>,
    /// GitHub logins (lowercase) whose issues may seed an owner's session in build mode.
    pub build_issues_from: Vec<String>,
    /// Seconds before a running turn gets a progress message; 0 means never.
    pub progress_after_secs: u64,
    pub delete_acks: bool,
    /// Group-chat answers longer than this (characters) become a head plus a file; 0 = off. At most 3000.
    pub group_reply_max_chars: usize,
    /// How many sessions may run a turn at once, at least 1.
    pub max_parallel: usize,
    pub permissions: Vec<PermissionRule>,
    /// Projects `/project` can switch between, `project_dir` first.
    pub projects: Vec<(String, PathBuf)>,
    /// Project folder → the branch PRs from the button go to, where it isn't the repository's default branch.
    pub pr_base: Vec<(PathBuf, String)>,
}

/// Where credentials come from. Abstracted so tests don't touch the real environment.
pub trait CredentialSource {
    fn env(&self, key: &str) -> Option<String>;
}

pub struct ProcessEnv;

impl CredentialSource for ProcessEnv {
    fn env(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }
}

pub fn default_config_path(env: &dyn CredentialSource) -> PathBuf {
    if let Some(dir) = env.env("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir).join("opencode-telegram/config.toml");
    }
    let home = env.env("HOME").unwrap_or_else(|| ".".into());
    PathBuf::from(home).join(".config/opencode-telegram/config.toml")
}

/// Why `dir` is one of the owner's own places that no admin may write, whatever the config lists: their home
/// folder or a folder above it, a hidden folder in it (`~/.config`, `~/.local`, `~/.ssh`...), or the XDG config,
/// data and state folders. `None`: none of these.
fn owners_own_place(dir: &Path, env: &dyn CredentialSource) -> Option<&'static str> {
    let resolved = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let dir = resolved(dir);
    let home = env
        .env("HOME")
        .filter(|h| h.starts_with('/'))
        .map(|h| resolved(Path::new(&h)));
    if let Some(home) = &home {
        if home.starts_with(&dir) {
            return Some("is or contains your home folder");
        }
        if let Ok(rest) = dir.strip_prefix(home)
            && rest
                .components()
                .next()
                .is_some_and(|c| c.as_os_str().to_string_lossy().starts_with('.'))
        {
            return Some("is inside a hidden folder in your home");
        }
    }
    let xdg = ["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME"]
        .iter()
        .filter_map(|k| env.env(k))
        .filter(|v| v.starts_with('/'))
        .map(|v| resolved(Path::new(&v)));
    for x in xdg {
        if x.starts_with(&dir) || dir.starts_with(&x) {
            return Some("overlaps your XDG config, data or state folder");
        }
    }
    None
}

fn default_database_path(env: &dyn CredentialSource) -> PathBuf {
    if let Some(dir) = env.env("STATE_DIRECTORY").filter(|v| !v.is_empty()) {
        // systemd's StateDirectory= may list several, colon separated.
        let first = dir.split(':').next().unwrap_or(&dir).to_string();
        return PathBuf::from(first).join("queue.sqlite3");
    }
    if let Some(dir) = env.env("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir).join("opencode-telegram/queue.sqlite3");
    }
    let home = env.env("HOME").unwrap_or_else(|| ".".into());
    PathBuf::from(home).join(".local/state/opencode-telegram/queue.sqlite3")
}

fn expand_home(path: &Path, env: &dyn CredentialSource) -> PathBuf {
    if let Ok(rest) = path.strip_prefix("~")
        && let Some(home) = env.env("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    path.to_path_buf()
}

fn read_secret_file(path: &Path, what: &str) -> Result<Secret> {
    let raw = std::fs::read_to_string(path).with_context(|| format!("cannot read {what} from {}", path.display()))?;
    let value = raw.trim();
    if value.is_empty() {
        bail!("{what} file {} is empty", path.display());
    }
    Ok(Secret::new(value))
}

/// Resolve one credential: systemd credential, then environment variable, then a configured file.
fn resolve_secret(
    env: &dyn CredentialSource,
    credential: &str,
    env_key: &str,
    file: Option<&Path>,
    // `<config folder>/credentials/<credential>`: where the README's manual install and `setup` store it.
    fallback: Option<PathBuf>,
    what: &str,
) -> Result<Option<Secret>> {
    if let Some(dir) = env.env("CREDENTIALS_DIRECTORY").filter(|v| !v.is_empty()) {
        let path = Path::new(&dir).join(credential);
        if path.exists() {
            return read_secret_file(&path, what).map(Some);
        }
    }
    if let Some(value) = env.env(env_key) {
        let value = value.trim().to_string();
        if value.is_empty() {
            bail!("{env_key} is set but empty");
        }
        return Ok(Some(Secret::new(value)));
    }
    if let Some(file) = file {
        let file = expand_home(file, env);
        return read_secret_file(&file, what).map(Some);
    }
    if let Some(path) = fallback.filter(|p| p.exists()) {
        return read_secret_file(&path, what).map(Some);
    }
    Ok(None)
}

fn check_loopback(url: &str) -> Result<()> {
    let parsed = url::Url::parse(url).with_context(|| format!("opencode.url {url:?} is not a valid URL"))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        bail!("opencode.url must use http or https");
    }
    let loopback = match parsed.host() {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => IpAddr::V4(ip).is_loopback(),
        Some(url::Host::Ipv6(ip)) => IpAddr::V6(ip).is_loopback(),
        None => false,
    };
    if !loopback {
        bail!(
            "opencode.url must point at a loopback address (127.0.0.1, ::1 or localhost); the bridge only talks to a local OpenCode service"
        );
    }
    Ok(())
}

impl Config {
    pub fn load(path: &Path, env: &dyn CredentialSource) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("cannot read config file {}", path.display()))?;
        Self::parse_inner(&text, env, true, path.parent())
    }

    /// Like [`Self::load`] for the read-only `watch` command: the bot token is neither read nor checked
    /// (it gets a placeholder), so a terminal without the bridge's credentials can still run it.
    pub fn load_for_watch(path: &Path, env: &dyn CredentialSource) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("cannot read config file {}", path.display()))?;
        Self::parse_inner(&text, env, false, path.parent())
    }

    #[cfg(test)]
    pub fn parse(text: &str, env: &dyn CredentialSource) -> Result<Self> {
        Self::parse_inner(text, env, true, None)
    }

    fn parse_inner(
        text: &str,
        env: &dyn CredentialSource,
        need_token: bool,
        config_dir: Option<&Path>,
    ) -> Result<Self> {
        let file: FileConfig = toml::from_str(text).context("invalid config file")?;

        if file.telegram.allowed_user_id.is_some_and(|id| id <= 0) || file.telegram.users.iter().any(|u| u.id <= 0) {
            bail!("Telegram user IDs (telegram.allowed_user_id, telegram.users) must be positive numbers");
        }
        if let Some(id) = file.telegram.allowed_chat_ids.iter().find(|id| **id >= 0) {
            bail!("telegram.allowed_chat_ids holds group chat IDs, which are negative (got {id})");
        }
        if !(1..=50).contains(&file.telegram.poll_timeout_secs) {
            bail!("telegram.poll_timeout_secs must be between 1 and 50");
        }
        check_loopback(&file.opencode.url)?;

        let project_dir = expand_home(&file.opencode.project_dir, env);
        if !project_dir.is_absolute() {
            bail!("opencode.project_dir must be an absolute path");
        }
        if file.opencode.agent.trim().is_empty() {
            bail!("opencode.agent must not be empty");
        }

        let mut projects = vec![(
            project_dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "default".into()),
            project_dir.clone(),
        )];
        for (name, dir) in &file.opencode.projects {
            let dir = expand_home(dir, env);
            if !dir.is_absolute() {
                bail!("opencode.projects.{name} must be an absolute path");
            }
            if name.trim().is_empty() || name.contains(char::is_whitespace) {
                bail!("project names must be single words (got {name:?})");
            }
            if dir == project_dir {
                projects[0].0 = name.clone();
            } else if projects.iter().any(|(n, _)| n.eq_ignore_ascii_case(name)) {
                // Names are matched without regard to case (`/project app`), so `App` and `app` would collide.
                bail!("duplicate project name {name:?} (names that differ only in case count as the same)");
            } else {
                projects.push((name.clone(), dir));
            }
        }

        let mut pr_base = Vec::new();
        for (name, branch) in &file.opencode.pr_base {
            let Some((_, dir)) = projects.iter().find(|(n, _)| n == name) else {
                bail!("opencode.pr_base.{name}: no project by that name");
            };
            if !crate::github::valid_branch(branch) {
                bail!("opencode.pr_base.{name}: {branch:?} is not a branch name");
            }
            pr_base.push((dir.clone(), branch.clone()));
        }

        let owners: Vec<i64> = file
            .telegram
            .users
            .iter()
            .filter(|u| u.role == Role::Owner)
            .map(|u| u.id)
            .chain(file.telegram.allowed_user_id)
            .collect();
        let owner = match owners.as_slice() {
            [] => {
                bail!("no owner: set telegram.allowed_user_id or add a [[telegram.users]] entry with role = \"owner\"")
            }
            [first, rest @ ..] if rest.iter().all(|o| o == first) => *first,
            _ => bail!("telegram: only one owner is allowed"),
        };
        let owner_name = file
            .telegram
            .owner_name
            .clone()
            .or_else(|| {
                file.telegram
                    .users
                    .iter()
                    .find(|u| u.role == Role::Owner && !u.name.trim().is_empty())
                    .map(|u| u.name.clone())
            })
            .map(|n| n.trim().to_string())
            .unwrap_or_else(|| "the owner".to_string());
        if owner_name.is_empty() || owner_name.chars().count() > 40 || owner_name.chars().any(char::is_control) {
            bail!("telegram.owner_name must be 1-40 characters on one line");
        }
        let mut guests: Vec<Guest> = Vec::new();
        for g in file.telegram.users.into_iter().filter(|u| u.role == Role::Admin) {
            if g.id <= 0 || g.id == owner || guests.iter().any(|o| o.id == g.id) {
                bail!(
                    "telegram.users: user ID {} must be positive, unique and not the owner's",
                    g.id
                );
            }
            let name = if g.name.trim().is_empty() {
                g.id.to_string()
            } else {
                g.name.trim().to_string()
            };
            // Everyone but the owner works in their own container, with their own OpenCode and their own copy of
            // the project: the owner's OpenCode runs as the owner, and its shell can't be fenced to a folder.
            let (Some(dir), Some(url), Some(container)) = (g.project_dir, g.opencode_url, g.container) else {
                bail!(
                    "telegram.users: admin {name} needs their own container: set project_dir (their own copy of the \
                     project), opencode_url and container. Everyone but the owner runs in a container; see \
                     the README (\"Sharing the bot\")"
                );
            };
            let dir = expand_home(&dir, env);
            if !dir.is_absolute() {
                bail!("telegram.users: {name}'s project_dir must be an absolute path");
            }
            let project = match g.project {
                Some(p) if !p.trim().is_empty() => p.trim().to_string(),
                _ => dir
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "project".into()),
            };
            check_loopback(&url).with_context(|| format!("telegram.users: {name}'s opencode_url"))?;
            let valid_container = !container.is_empty()
                && container.len() <= 64
                && container.starts_with(|c: char| c.is_ascii_alphanumeric())
                && container
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
            if !valid_container {
                bail!(
                    "telegram.users: {name}'s container {container:?} must be letters, digits, '_', '.' or '-' \
                     (at most 64, starting with a letter or digit)"
                );
            }
            let credential = guest_password_credential(g.id);
            let password = resolve_secret(
                env,
                &credential,
                &format!("{OPENCODE_PASSWORD_ENV}_{}", g.id),
                g.opencode_password_file.as_deref(),
                config_dir.map(|d| d.join("credentials").join(&credential)),
                "admin OpenCode password",
            )?;
            let password = match password {
                Some(p) => p,
                // `watch` runs without the bridge's credentials; it shows that person's OpenCode as unreachable.
                None if !need_token => Secret::new(""),
                None => bail!(
                    "telegram.users: no OpenCode password for {name}: provide the systemd credential {credential}, set \
                     {OPENCODE_PASSWORD_ENV}_{}, or set opencode_password_file",
                    g.id
                ),
            };
            let providers = match g.providers {
                Some(p) if !p.is_empty() => p,
                _ => bail!("telegram.users: admin {name} needs `providers`, e.g. providers = [\"claude-agent\"]"),
            };
            if let Some(m) = &g.model
                && !providers.iter().any(|p| m.starts_with(&format!("{p}/")))
            {
                bail!("telegram.users: {name}'s model {m:?} is not from one of their providers");
            }
            guests.push(Guest {
                id: g.id,
                name,
                project: (project, dir),
                opencode: GuestOpenCode {
                    url: url.trim_end_matches('/').to_string(),
                    password,
                    container,
                },
                providers,
                model: g.model,
                build: g.build,
                start_in_build: g.start_in_build,
                external_dirs: g.external_dirs,
            });
        }

        // Trusted-user settings: starting in build needs a build level, extra folders need `full`, and every folder
        // must be a plain absolute path (a glob character would widen the rule).
        let check_dirs = |who: &str, dirs: &[PathBuf]| -> Result<()> {
            for d in dirs {
                let text = d.to_string_lossy();
                let plain = d.is_absolute()
                    && d.components()
                        .all(|c| !matches!(c, Component::ParentDir | Component::CurDir))
                    && d.components().count() > 3
                    && d.components().collect::<PathBuf>().as_os_str() == d.as_os_str()
                    && !text.contains(['*', '?', '[', ']', '{', '}']);
                if !plain {
                    bail!(
                        "{who}: external_dirs entry {text:?} must be an absolute folder (not / or a top-level folder), without .. or wildcards, written plainly (no trailing /, // or /./)"
                    );
                }
            }
            Ok(())
        };
        for g in &guests {
            if g.start_in_build && g.build == BuildLevel::None {
                bail!("telegram.users: {} has start_in_build but no build level", g.name);
            }
            if !g.external_dirs.is_empty() && g.build != BuildLevel::Full {
                bail!(
                    "telegram.users: {} has external_dirs, which needs build = \"full\"",
                    g.name
                );
            }
            check_dirs(&g.name, &g.external_dirs)?;
        }
        let owner_external_dirs = file.opencode.external_dirs.clone();
        check_dirs("opencode", &owner_external_dirs)?;
        for login in &file.opencode.build_issues_from {
            let ok =
                !login.is_empty() && login.len() <= 39 && login.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
            if !ok {
                bail!("opencode.build_issues_from: {login:?} is not a GitHub login");
            }
        }

        let token = if need_token {
            let token = resolve_secret(
                env,
                BOT_TOKEN_CREDENTIAL,
                BOT_TOKEN_ENV,
                file.telegram.token_file.as_deref(),
                config_dir.map(|d| d.join("credentials").join(BOT_TOKEN_CREDENTIAL)),
                "Telegram bot token",
            )?
            .with_context(|| {
                format!(
                    "no Telegram bot token: provide the systemd credential {BOT_TOKEN_CREDENTIAL}, set {BOT_TOKEN_ENV}, or set telegram.token_file (or put it in credentials/{BOT_TOKEN_CREDENTIAL} next to the config file)"
                )
            })?;
            if !token.expose().contains(':') {
                bail!("the Telegram bot token does not look like a bot token (expected <id>:<secret>)");
            }
            token
        } else {
            Secret::new("0:unused-by-watch".to_string())
        };

        let password = resolve_secret(
            env,
            OPENCODE_PASSWORD_CREDENTIAL,
            OPENCODE_PASSWORD_ENV,
            file.opencode.password_file.as_deref(),
            config_dir.map(|d| d.join("credentials").join(OPENCODE_PASSWORD_CREDENTIAL)),
            "OpenCode password",
        )?;

        // OpenCode agents start from "allow everything", so a custom list that does not begin by denying everything
        // would leave web tools, session search, subagents and more open in every session.
        if let Some(rules) = &file.opencode.permissions {
            let first = rules.first();
            if !first.is_some_and(|r| r.action == "*" && r.resource == "*" && r.effect == "deny") {
                bail!(
                    "opencode.permissions must start with a rule that denies everything (action \"*\", resource \"*\", \
                     effect \"deny\"), then allow back what you need; the built-in list is the safe default"
                );
            }
        }
        let database = match file.storage.database {
            Some(p) => expand_home(&p, env),
            None => default_database_path(env),
        };
        // The database holds every person's prompts and the files they sent; a session that can read its
        // project must never be able to read it.
        let resolved = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let db_dir = database.parent().map(resolved).unwrap_or_default();
        if let Some((name, _)) = projects
            .iter()
            .find(|(_, dir)| database.starts_with(dir) || db_dir.starts_with(resolved(dir)))
        {
            bail!("storage.database must not be inside a project folder (it is inside project {name})");
        }

        // Likewise the bot token and OpenCode password: a project like `~/.config` would let a read-only session read
        // them (and send them to the model provider and the chat).
        let secret_places: Vec<PathBuf> = config_dir
            .map(Path::to_path_buf)
            .into_iter()
            .chain(file.telegram.token_file.iter().map(|f| expand_home(f, env)))
            .chain(file.opencode.password_file.iter().map(|f| expand_home(f, env)))
            .collect();
        for (name, dir) in &projects {
            let dir = resolved(dir);
            if secret_places.iter().any(|f| resolved(f).starts_with(&dir)) {
                bail!(
                    "project {name} contains the bridge's config or credential files; choose a narrower project folder \
                     (a session that can read it could read the bot token and OpenCode password)"
                );
            }
        }

        let extra_dirs = owner_external_dirs
            .iter()
            .chain(guests.iter().flat_map(|g| g.external_dirs.iter()));
        for dir in extra_dirs {
            let dir = resolved(dir);
            if secret_places.iter().any(|f| resolved(f).starts_with(&dir)) {
                bail!(
                    "an external_dirs folder contains the bridge's config or credential files; choose a narrower folder"
                );
            }
        }

        // Each admin's container must be a wall of its own: its folders shared with nobody (it can write them, and
        // whoever works there next would run what it left), its own port and its own password.
        let port_of = |u: &str| url::Url::parse(u).ok().and_then(|u| u.port_or_known_default());
        let owner_folders: Vec<PathBuf> = projects
            .iter()
            .map(|(_, d)| d.clone())
            .chain(owner_external_dirs.iter().cloned())
            .collect();
        let overlaps = |a: &Path, b: &Path| {
            let (a, b) = (resolved(a), resolved(b));
            a.starts_with(&b) || b.starts_with(&a)
        };
        for (i, g) in guests.iter().enumerate() {
            let theirs: Vec<&PathBuf> = std::iter::once(&g.project.1).chain(g.external_dirs.iter()).collect();
            for d in &theirs {
                if owner_folders.iter().any(|o| overlaps(d, o)) {
                    bail!(
                        "telegram.users: {}'s folder {} is, contains or is inside one of the owner's folders; give them \
                         their own copy elsewhere",
                        g.name,
                        d.display()
                    );
                }
                if let Some(why) = owners_own_place(d, env) {
                    bail!(
                        "telegram.users: {}'s folder {} {why}: their agent could plant settings or keys that run as \
                         you. Give them a folder of their own, such as ~/opencode-guests/{}/<project>",
                        g.name,
                        d.display(),
                        g.name
                    );
                }
                // The database's folder also holds /undo's backups.
                if database.starts_with(d) || overlaps(&db_dir, d) {
                    bail!(
                        "telegram.users: {}'s folder {} is, contains or is inside the database's folder",
                        g.name,
                        d.display()
                    );
                }
                if secret_places.iter().any(|f| overlaps(f, d)) {
                    bail!(
                        "telegram.users: {}'s folder {} overlaps the bridge's config or credential files",
                        g.name,
                        d.display()
                    );
                }
            }
            for other in &guests[i + 1..] {
                let shared = theirs.iter().any(|d| {
                    std::iter::once(&other.project.1)
                        .chain(other.external_dirs.iter())
                        .any(|o| overlaps(d, o))
                });
                if shared {
                    bail!(
                        "telegram.users: {} and {} share a folder; each needs their own",
                        g.name,
                        other.name
                    );
                }
                if port_of(&g.opencode.url) == port_of(&other.opencode.url) {
                    bail!(
                        "telegram.users: {} and {} use the same opencode_url port",
                        g.name,
                        other.name
                    );
                }
                if g.opencode.container == other.opencode.container {
                    bail!("telegram.users: {} and {} use the same container", g.name, other.name);
                }
                if !g.opencode.password.expose().is_empty() && g.opencode.password == other.opencode.password {
                    bail!(
                        "telegram.users: {} and {} have the same OpenCode password",
                        g.name,
                        other.name
                    );
                }
            }
            if port_of(&g.opencode.url) == port_of(&file.opencode.url) {
                bail!(
                    "telegram.users: {}'s opencode_url uses the owner's OpenCode port; it must be their container's",
                    g.name
                );
            }
            if !g.opencode.password.expose().is_empty() && password.as_ref() == Some(&g.opencode.password) {
                bail!(
                    "telegram.users: {}'s OpenCode password is the owner's; their container needs its own",
                    g.name
                );
            }
        }

        Ok(Config {
            telegram: TelegramConfig {
                token,
                allowed_user_id: owner,
                allowed_chat_ids: file.telegram.allowed_chat_ids,
                guests,
                api_base: file.telegram.api_base.trim_end_matches('/').to_string(),
                poll_timeout_secs: file.telegram.poll_timeout_secs,
                owner_name,
            },
            opencode: OpenCodeConfig {
                url: file.opencode.url.trim_end_matches('/').to_string(),
                username: file.opencode.username,
                password,
                project_dir,
                agent: file.opencode.agent,
                model: file.opencode.model.map(|m| ModelRef {
                    provider_id: m.provider_id,
                    id: m.id,
                    variant: m.variant,
                }),
                btw_during_turn: file.opencode.btw_during_turn,
                silence_alert_secs: file.opencode.silence_alert_secs,
                stuck_after_secs: file.opencode.stuck_after_secs,
                owner_starts_in_build: file.opencode.owner_starts_in_build,
                external_dirs: owner_external_dirs,
                build_issues_from: file
                    .opencode
                    .build_issues_from
                    .iter()
                    .map(|l| l.to_lowercase())
                    .collect(),
                progress_after_secs: file.opencode.progress_after_secs,
                delete_acks: file.opencode.delete_acks,
                group_reply_max_chars: file.opencode.group_reply_max_chars.min(3000),
                max_parallel: file.opencode.max_parallel.max(1),
                permissions: file.opencode.permissions.unwrap_or_else(default_permissions),
                projects,
                pr_base,
            },
            database,
            digest_minute_utc: digest_minute_utc(&file.digest)?,
        })
    }
}

fn digest_minute_utc(d: &DigestFile) -> Result<Option<u32>> {
    let Some(t) = &d.time else { return Ok(None) };
    let parsed = t
        .split_once(':')
        .and_then(|(h, m)| Some((h.parse::<i32>().ok()?, m.parse::<i32>().ok()?)));
    let Some((h, m)) = parsed.filter(|(h, m)| (0..24).contains(h) && (0..60).contains(m)) else {
        bail!("digest.time must look like 08:00");
    };
    if !(-14 * 60..=14 * 60).contains(&d.utc_offset_minutes) {
        bail!("digest.utc_offset_minutes must be between -840 and 840");
    }
    Ok(Some((h * 60 + m - d.utc_offset_minutes).rem_euclid(1440) as u32))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct FakeEnv(HashMap<&'static str, String>);

    impl CredentialSource for FakeEnv {
        fn env(&self, key: &str) -> Option<String> {
            self.0.get(key).cloned()
        }
    }

    fn env(pairs: &[(&'static str, &str)]) -> FakeEnv {
        FakeEnv(pairs.iter().map(|(k, v)| (*k, v.to_string())).collect())
    }

    const MINIMAL: &str = r#"
        [telegram]
        allowed_user_id = 42

        [opencode]
        project_dir = "/srv/project"
    "#;

    #[test]
    fn owner_name_comes_from_the_setting_or_the_owner_entry() {
        let e = env(&[(BOT_TOKEN_ENV, "1:a")]);
        assert_eq!(Config::parse(MINIMAL, &e).unwrap().telegram.owner_name, "the owner");
        let set = MINIMAL.replace("allowed_user_id = 42", "allowed_user_id = 42\nowner_name = \" Tim \"");
        assert_eq!(Config::parse(&set, &e).unwrap().telegram.owner_name, "Tim");
        let entry = format!("{MINIMAL}\n[[telegram.users]]\nid = 42\nname = \"Sam\"\nrole = \"owner\"\n");
        assert_eq!(Config::parse(&entry, &e).unwrap().telegram.owner_name, "Sam");
        for bad in ["", "a\\nb", &"x".repeat(41)] {
            let t = MINIMAL.replace(
                "allowed_user_id = 42",
                &format!("allowed_user_id = 42\nowner_name = \"{bad}\""),
            );
            assert!(Config::parse(&t, &e).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn build_issues_from_takes_github_logins_only() {
        let e = env(&[(BOT_TOKEN_ENV, "123:abc"), ("HOME", "/home/u")]);
        let ok = MINIMAL.replace("project_dir", "build_issues_from = [\"Tim-C\"]\n        project_dir");
        assert_eq!(Config::parse(&ok, &e).unwrap().opencode.build_issues_from, ["tim-c"]);
        assert!(
            Config::parse(MINIMAL, &e)
                .unwrap()
                .opencode
                .build_issues_from
                .is_empty(),
            "off by default"
        );
        for bad in ["", "a b", "*", "x/y"] {
            let t = MINIMAL.replace(
                "project_dir",
                &format!("build_issues_from = [{bad:?}]\n        project_dir"),
            );
            assert!(Config::parse(&t, &e).is_err(), "{bad}");
        }
    }

    #[test]
    fn project_names_that_differ_only_in_case_are_refused() {
        let e = env(&[(BOT_TOKEN_ENV, "123:abc"), ("HOME", "/home/u")]);
        let text = format!("{MINIMAL}\n[opencode.projects]\nApp = \"/srv/a\"\napp = \"/srv/b\"\n");
        let err = Config::parse(&text, &e).unwrap_err().to_string();
        assert!(err.contains("duplicate project name"), "{err}");
    }

    #[test]
    fn minimal_config_uses_defaults() {
        let cfg = Config::parse(MINIMAL, &env(&[(BOT_TOKEN_ENV, "123:abc"), ("HOME", "/home/u")])).unwrap();
        assert_eq!(cfg.telegram.allowed_user_id, 42);
        assert_eq!(cfg.opencode.url, "http://127.0.0.1:49374");
        assert_eq!(cfg.opencode.username, "opencode");
        assert_eq!(cfg.opencode.agent, "plan");
        assert!(cfg.opencode.password.is_none());
        assert!(cfg.opencode.btw_during_turn);
        assert_eq!(cfg.opencode.silence_alert_secs, 300);
        assert_eq!(cfg.opencode.progress_after_secs, 10);
        assert_eq!(cfg.opencode.max_parallel, 3);
        assert_eq!(
            cfg.database,
            PathBuf::from("/home/u/.local/state/opencode-telegram/queue.sqlite3")
        );
        assert_eq!(cfg.opencode.permissions, default_permissions());
    }

    /// OpenCode's last-match-wins evaluation with `*` globs (no match is an `ask`, which nobody can answer).
    fn effect(rules: &[PermissionRule], action: &str, resource: &str) -> String {
        let glob = |pattern: &str, text: &str| {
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
        };
        rules
            .iter()
            .rev()
            .find(|r| glob(&r.action, action) && glob(&r.resource, resource))
            .map_or("ask".into(), |r| r.effect.clone())
    }

    #[test]
    fn plan_rules_allow_only_reading_and_searching() {
        let rules = default_permissions();
        for (action, resource, want) in [
            ("read", "src/main.rs", "allow"),
            ("read", ".env", "deny"),
            ("read", "config/.env.local", "deny"),
            ("read", ".env.example", "allow"),
            ("read", ".npmrc", "deny"),
            ("read", "home/.netrc", "deny"),
            ("read", ".ssh/id_ed25519", "deny"),
            ("read", "certs/server.pem", "deny"),
            ("read", "gh/hosts.yml", "deny"),
            ("read", "credentials.json", "deny"),
            ("read", "src/keys.rs", "allow"),
            ("grep", "TODO", "allow"),
            ("glob", "**/*.rs", "allow"),
            ("todowrite", "*", "allow"),
            ("edit", "x", "deny"),
            ("shell", "ls", "deny"),
            ("external_directory", "/etc/*", "deny"),
            ("question", "*", "deny"),
            ("subagent", "explore", "deny"),
            ("opencode.session.search", "*", "deny"),
            ("automation_create", "*", "deny"),
            ("worktree_create", "*", "deny"),
            ("webfetch", "https://x.test", "deny"),
            ("execute", "*", "deny"),
        ] {
            assert_eq!(effect(&rules, action, resource), want, "{action} {resource}");
        }
    }

    #[test]
    fn the_database_must_not_be_inside_a_project() {
        let e = env(&[(BOT_TOKEN_ENV, "123:x")]);
        for db in ["/srv/project/q.sqlite3", "/srv/other/sub/q.sqlite3"] {
            let text =
                format!("{MINIMAL}\n[opencode.projects]\nother = \"/srv/other\"\n[storage]\ndatabase = \"{db}\"\n");
            let err = Config::parse(&text, &e).unwrap_err().to_string();
            assert!(err.contains("must not be inside a project"), "{db}: {err}");
        }
        let ok = format!("{MINIMAL}\n[storage]\ndatabase = \"/srv/project-state/q.sqlite3\"\n");
        assert!(
            Config::parse(&ok, &e).is_ok(),
            "a sibling folder with a similar name is fine"
        );
    }

    #[test]
    fn systemd_credentials_take_priority() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(BOT_TOKEN_CREDENTIAL), "999:from-cred\n").unwrap();
        std::fs::write(dir.path().join(OPENCODE_PASSWORD_CREDENTIAL), "pw\n").unwrap();
        let e = env(&[
            ("CREDENTIALS_DIRECTORY", dir.path().to_str().unwrap()),
            (BOT_TOKEN_ENV, "123:from-env"),
            ("STATE_DIRECTORY", "/var/lib/x"),
        ]);
        let cfg = Config::parse(MINIMAL, &e).unwrap();
        assert_eq!(cfg.telegram.token.expose(), "999:from-cred");
        assert_eq!(cfg.opencode.password.unwrap().expose(), "pw");
        assert_eq!(cfg.database, PathBuf::from("/var/lib/x/queue.sqlite3"));
    }

    #[test]
    fn digest_time_is_converted_to_utc() {
        let with = |extra: &str| Config::parse(&format!("{MINIMAL}\n{extra}"), &env(&[(BOT_TOKEN_ENV, "1:a")]));
        assert_eq!(with("").unwrap().digest_minute_utc, None);
        let t = |toml: &str| with(toml).unwrap().digest_minute_utc;
        assert_eq!(t("[digest]\ntime = \"08:00\""), Some(480));
        assert_eq!(t("[digest]\ntime = \"08:00\"\nutc_offset_minutes = 120"), Some(360));
        assert_eq!(t("[digest]\ntime = \"01:00\"\nutc_offset_minutes = 120"), Some(1380));
        assert!(with("[digest]\ntime = \"25:00\"").is_err());
        assert!(with("[digest]\ntime = \"nine\"").is_err());
        for off in ["841", "-841", "-2147483648", "2147483647"] {
            let e = with(&format!("[digest]\ntime = \"08:00\"\nutc_offset_minutes = {off}"));
            assert!(e.unwrap_err().to_string().contains("utc_offset_minutes"), "{off}");
        }
    }

    #[test]
    fn missing_token_is_reported_without_values() {
        let err = Config::parse(MINIMAL, &env(&[])).unwrap_err().to_string();
        assert!(err.contains("no Telegram bot token"), "{err}");
    }

    #[test]
    fn watch_needs_no_bot_token_even_a_malformed_one() {
        let (text, home) = (MINIMAL, ("HOME", "/home/x"));
        let cfg = Config::parse_inner(text, &env(&[home]), false, None).unwrap();
        assert!(cfg.telegram.token.expose().contains(':'));
        let bad = env(&[home, (BOT_TOKEN_ENV, "garbage")]);
        assert!(Config::parse(text, &bad).is_err());
        assert!(Config::parse_inner(text, &bad, false, None).is_ok());
    }

    #[test]
    fn rejects_non_loopback_url() {
        let text = MINIMAL.replace("[opencode]", "[opencode]\nurl = \"http://10.0.0.5:4096\"");
        let err = Config::parse(&text, &env(&[(BOT_TOKEN_ENV, "1:a")]))
            .unwrap_err()
            .to_string();
        assert!(err.contains("loopback"), "{err}");
        for ok in ["http://localhost:1", "http://[::1]:2", "http://127.0.0.2:3"] {
            let text = MINIMAL.replace("[opencode]", &format!("[opencode]\nurl = \"{ok}\""));
            Config::parse(&text, &env(&[(BOT_TOKEN_ENV, "1:a")])).unwrap();
        }
    }

    #[test]
    fn rejects_relative_project_dir_and_bad_user() {
        let text = MINIMAL.replace("/srv/project", "relative/dir");
        assert!(Config::parse(&text, &env(&[(BOT_TOKEN_ENV, "1:a")])).is_err());
        let text = MINIMAL.replace("42", "0");
        assert!(Config::parse(&text, &env(&[(BOT_TOKEN_ENV, "1:a")])).is_err());
    }

    #[test]
    fn example_config_parses() {
        let text = include_str!("../examples/config.example.toml");
        let cfg = Config::parse(text, &env(&[(BOT_TOKEN_ENV, "1:a"), ("HOME", "/h")])).unwrap();
        assert_eq!(cfg.opencode.permissions, default_permissions());
    }

    #[test]
    fn pr_base_names_a_known_project_and_a_plain_branch() {
        let with = |extra: &str| {
            MINIMAL.replace(
                "project_dir = \"/srv/project\"",
                &format!("project_dir = \"/srv/project\"\n[opencode.projects]\nother = \"/srv/other\"\n[opencode.pr_base]\n{extra}"),
            )
        };
        let e = env(&[(BOT_TOKEN_ENV, "1:a")]);
        let cfg = Config::parse(&with("other = \"develop\""), &e).unwrap();
        assert_eq!(
            cfg.opencode.pr_base,
            vec![(PathBuf::from("/srv/other"), "develop".to_string())]
        );
        assert!(Config::parse(&with("nope = \"develop\""), &e).is_err());
        assert!(Config::parse(&with("other = \"--evil\""), &e).is_err());
        assert!(Config::parse(MINIMAL, &e).unwrap().opencode.pr_base.is_empty());
    }

    #[test]
    fn projects_list_starts_with_project_dir() {
        let text = MINIMAL.replace(
            "project_dir = \"/srv/project\"",
            "project_dir = \"/srv/project\"\n[opencode.projects]\nmain = \"/srv/project\"\nother = \"~/code/other\"",
        );
        let cfg = Config::parse(&text, &env(&[(BOT_TOKEN_ENV, "1:a"), ("HOME", "/h")])).unwrap();
        assert_eq!(
            cfg.opencode.projects,
            vec![
                ("main".to_string(), PathBuf::from("/srv/project")),
                ("other".to_string(), PathBuf::from("/h/code/other"))
            ]
        );
        let cfg = Config::parse(MINIMAL, &env(&[(BOT_TOKEN_ENV, "1:a")])).unwrap();
        assert_eq!(
            cfg.opencode.projects,
            vec![("project".to_string(), PathBuf::from("/srv/project"))]
        );
    }

    #[test]
    fn group_chat_ids_must_be_negative() {
        let e = env(&[(BOT_TOKEN_ENV, "1:a"), ("OPENCODE_PASSWORD_7", "pw7")]);
        let text = MINIMAL.replace(
            "allowed_user_id = 42",
            "allowed_user_id = 42\nallowed_chat_ids = [-1001234]",
        );
        assert_eq!(Config::parse(&text, &e).unwrap().telegram.allowed_chat_ids, [-1001234]);
        let text = MINIMAL.replace("allowed_user_id = 42", "allowed_user_id = 42\nallowed_chat_ids = [5]");
        assert!(Config::parse(&text, &e).unwrap_err().to_string().contains("negative"));
        assert!(Config::parse(MINIMAL, &e).unwrap().telegram.allowed_chat_ids.is_empty());

        let with_guest = MINIMAL.replace(
            "allowed_user_id = 42",
            "allowed_user_id = 42\n[[telegram.users]]\nid = 7\nname = \"sam\"\nrole = \"admin\"\nproject_dir = \"/srv/sam/project\"\nopencode_url = \"http://127.0.0.1:4801\"\ncontainer = \"otb-sam\"\nproviders = [\"claude-agent\"]",
        );
        let g = &Config::parse(&with_guest, &e).unwrap().telegram.guests[0];
        assert_eq!((g.id, g.name.as_str(), g.project.0.as_str()), (7, "sam", "project"));
        assert_eq!(g.providers, ["claude-agent"]);
        assert_eq!(g.opencode.password.expose(), "pw7");
        assert!(
            Config::parse(&with_guest.replace("id = 7", "id = 42"), &e).is_err(),
            "owner as admin"
        );
        let owner_in_list = with_guest.replace("allowed_user_id = 42", "[[telegram.users]]\nid = 42\nrole = \"owner\"");
        assert_eq!(Config::parse(&owner_in_list, &e).unwrap().telegram.allowed_user_id, 42);
        assert!(
            Config::parse(&with_guest.replace("role = \"admin\"", "role = \"owner\""), &e).is_err(),
            "two owners"
        );
    }

    #[test]
    fn secret_never_prints() {
        let s = Secret::new("123:supersecret");
        assert!(!format!("{s:?} {s}").contains("supersecret"));
        let cfg = Config::parse(MINIMAL, &env(&[(BOT_TOKEN_ENV, "123:supersecret")])).unwrap();
        assert!(!format!("{cfg:?}").contains("supersecret"));
    }

    #[test]
    fn custom_permissions_and_model() {
        let text = format!(
            "{MINIMAL}\n[opencode.model]\nprovider_id = \"anthropic\"\nid = \"claude\"\n\n[[opencode.permissions]]\naction = \"*\"\nresource = \"*\"\neffect = \"deny\"\n\n[[opencode.permissions]]\naction = \"read\"\nresource = \"*\"\neffect = \"allow\"\n"
        );
        let cfg = Config::parse(&text, &env(&[(BOT_TOKEN_ENV, "1:a")])).unwrap();
        assert_eq!(cfg.opencode.permissions.len(), 2);
        assert_eq!(cfg.opencode.model.unwrap().provider_id, "anthropic");
    }

    #[test]
    fn a_rule_list_that_does_not_start_by_denying_everything_is_refused() {
        // The old four-deny list from earlier example configs.
        let old =
            format!("{MINIMAL}\n[[opencode.permissions]]\naction = \"edit\"\nresource = \"*\"\neffect = \"deny\"\n");
        let err = Config::parse(&old, &env(&[(BOT_TOKEN_ENV, "1:a")])).unwrap_err();
        assert!(err.to_string().contains("denies everything"), "{err}");
        let empty = format!("{MINIMAL}\n[opencode]\npermissions = []\n");
        assert!(Config::parse(&empty, &env(&[(BOT_TOKEN_ENV, "1:a")])).is_err());
    }

    #[test]
    fn credentials_next_to_the_config_file_are_found_without_token_file() {
        let dir = tempfile::tempdir().unwrap();
        let creds = dir.path().join("credentials");
        std::fs::create_dir(&creds).unwrap();
        std::fs::write(creds.join(BOT_TOKEN_CREDENTIAL), "1:from-folder\n").unwrap();
        std::fs::write(creds.join(OPENCODE_PASSWORD_CREDENTIAL), "pw-folder\n").unwrap();
        let cfg_path = dir.path().join("config.toml");
        std::fs::write(&cfg_path, MINIMAL).unwrap();
        let cfg = Config::load(&cfg_path, &env(&[])).unwrap();
        assert_eq!(cfg.telegram.token.expose(), "1:from-folder");
        assert_eq!(cfg.opencode.password.as_ref().unwrap().expose(), "pw-folder");
        // An environment variable still wins.
        let cfg = Config::load(&cfg_path, &env(&[(BOT_TOKEN_ENV, "2:from-env")])).unwrap();
        assert_eq!(cfg.telegram.token.expose(), "2:from-env");
    }

    #[test]
    fn a_project_that_contains_the_config_or_credential_files_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_dir = dir.path().join("dotconfig/opencode-telegram");
        std::fs::create_dir_all(cfg_dir.join("credentials")).unwrap();
        std::fs::write(cfg_dir.join("credentials").join(BOT_TOKEN_CREDENTIAL), "1:tok").unwrap();
        let cfg_path = cfg_dir.join("config.toml");
        let text = |project: &Path| {
            format!(
                "[telegram]\nallowed_user_id = 1\n[opencode]\nproject_dir = \"{}\"\n[storage]\ndatabase = \"{}\"\n",
                project.display(),
                dir.path().join("state/q.sqlite3").display()
            )
        };
        std::fs::write(&cfg_path, text(&dir.path().join("dotconfig"))).unwrap();
        let err = Config::load(&cfg_path, &env(&[])).unwrap_err();
        assert!(err.to_string().contains("contains the bridge's config"), "{err}");
        // A separate project folder is fine.
        std::fs::create_dir(dir.path().join("proj")).unwrap();
        std::fs::write(&cfg_path, text(&dir.path().join("proj"))).unwrap();
        Config::load(&cfg_path, &env(&[])).unwrap();
    }

    #[test]
    fn extra_folders_are_allowed_after_the_blanket_deny_and_only_when_listed() {
        let none = build_permissions(BuildLevel::Full, &[]);
        assert_eq!(effect(&none, "external_directory", "/srv/trees/a/x.rs"), "deny");
        let dirs = vec![PathBuf::from("/srv/work/trees")];
        let rules = build_permissions(BuildLevel::Full, &dirs);
        assert_eq!(effect(&rules, "external_directory", "/srv/work/trees/a/x.rs"), "allow");
        assert_eq!(effect(&rules, "external_directory", "/srv/work/trees"), "allow");
        assert_eq!(effect(&rules, "external_directory", "/srv/work/other/x.rs"), "deny");
        assert_eq!(effect(&rules, "external_directory", "/etc/passwd"), "deny");
        assert_eq!(effect(&rules, "subagent", "x"), "deny");
        // The read denies for credential files still hold inside it.
        assert_eq!(effect(&rules, "read", "/srv/work/trees/a/.env"), "deny");
    }

    #[test]
    fn trusted_user_settings_are_validated() {
        let user = |extra: &str| {
            format!(
                "{MINIMAL}\n[[telegram.users]]\nid = 5\nname = \"x\"\nrole = \"admin\"\nproject_dir = \"/srv/x/project\"\nopencode_url = \"http://127.0.0.1:4801\"\ncontainer = \"otb-x\"\nproviders = [\"p\"]\n{extra}\n"
            )
        };
        let e = env(&[(BOT_TOKEN_ENV, "1:a"), ("OPENCODE_PASSWORD_5", "pw5")]);
        // OK: full build, start in build, a plain worktree folder.
        let ok = user("build = \"full\"\nstart_in_build = true\nexternal_dirs = [\"/srv/work/trees\"]");
        let cfg = Config::parse(&ok, &e).unwrap();
        assert!(cfg.telegram.guests[0].start_in_build);
        // start_in_build without a build level; folders without `full`; wildcards, relative, .., top-level folders.
        assert!(Config::parse(&user("start_in_build = true"), &e).is_err());
        assert!(Config::parse(&user("build = \"edits\"\nexternal_dirs = [\"/srv/work/trees\"]"), &e).is_err());
        for bad in [
            "/srv/work/*",
            "relative/dir",
            "/srv/work/../etc",
            "/",
            "/home",
            "/home/me",
            "/srv/work/trees/",
            "/srv/work//trees",
            "/srv/work/./trees",
        ] {
            let t = user(&format!("build = \"full\"\nexternal_dirs = [\"{bad}\"]"));
            assert!(Config::parse(&t, &e).is_err(), "{bad}");
        }
        // The owner's own settings are checked the same way.
        let owner = MINIMAL.replace(
            "project_dir = \"/srv/project\"",
            "project_dir = \"/srv/project\"\nexternal_dirs = [\"/srv/*/x\"]",
        );
        let err = Config::parse(&owner, &e).unwrap_err();
        assert!(err.to_string().contains("external_dirs"), "{err}");
        let fine = MINIMAL.replace(
            "project_dir = \"/srv/project\"",
            "project_dir = \"/srv/project\"\nexternal_dirs = [\"/srv/work/trees\"]",
        );
        assert!(Config::parse(&fine, &e).is_ok());
    }

    #[test]
    fn everyone_but_the_owner_needs_a_container_of_their_own() {
        let admin = |id: i64, dir: &str, port: u16, container: &str| {
            format!(
                "[[telegram.users]]\nid = {id}\nname = \"u{id}\"\nrole = \"admin\"\nproject_dir = \"{dir}\"\nopencode_url = \"http://127.0.0.1:{port}\"\ncontainer = \"{container}\"\nproviders = [\"p\"]\n"
            )
        };
        let cfg = |admins: &str, extra: &str| {
            MINIMAL
                .replace("allowed_user_id = 42", &format!("allowed_user_id = 42\n{admins}"))
                .replace(
                    "project_dir = \"/srv/project\"",
                    &format!("project_dir = \"/srv/project\"\n{extra}"),
                )
        };
        let e = env(&[
            (BOT_TOKEN_ENV, "1:a"),
            (OPENCODE_PASSWORD_ENV, "owner-pw"),
            ("OPENCODE_PASSWORD_7", "pw7"),
            ("OPENCODE_PASSWORD_8", "pw8"),
        ]);
        let two = format!(
            "{}{}",
            admin(7, "/srv/a/project", 4801, "otb-a"),
            admin(8, "/srv/b/project", 4802, "otb-b")
        );
        let ok = Config::parse(&cfg(&two, ""), &e).unwrap();
        assert_eq!(ok.telegram.guests[1].opencode.url, "http://127.0.0.1:4802");
        assert_eq!(ok.telegram.guests[1].opencode.container, "otb-b");

        let refused = |text: String, why: &str| {
            let err = format!("{:#}", Config::parse(&text, &e).unwrap_err());
            assert!(err.contains(why), "expected {why:?}, got {err}");
        };
        // The old form: an admin on one of the owner's projects, in the owner's OpenCode.
        refused(
            cfg(
                "[[telegram.users]]\nid = 7\nrole = \"admin\"\nproject = \"project\"\nproviders = [\"p\"]\n",
                "",
            ),
            "needs their own container",
        );
        // The owner's own places, listed in the config or not.
        let home = env(&[
            (BOT_TOKEN_ENV, "1:a"),
            (OPENCODE_PASSWORD_ENV, "owner-pw"),
            ("OPENCODE_PASSWORD_7", "pw7"),
            ("HOME", "/home/owner"),
            ("XDG_DATA_HOME", "/data/owner"),
        ]);
        let refused_home = |dir: &str, why: &str| {
            let err = format!(
                "{:#}",
                Config::parse(&cfg(&admin(7, dir, 4801, "otb-a"), ""), &home).unwrap_err()
            );
            assert!(err.contains(why), "{dir}: expected {why:?}, got {err}");
        };
        refused_home("/home/owner", "home folder");
        refused_home("/home", "home folder");
        refused_home("/home/owner/.config/opencode", "hidden folder");
        refused_home("/home/owner/.local/share/opencode", "hidden folder");
        refused_home("/home/owner/.ssh", "hidden folder");
        refused_home("/data/owner/x", "XDG");
        Config::parse(
            &cfg(&admin(7, "/home/owner/opencode-guests/u7/p", 4801, "otb-a"), ""),
            &home,
        )
        .unwrap();
        // ... and the database's folder, which also holds /undo's backups.
        refused(
            cfg(&admin(7, "/var/lib/x/guest", 4801, "otb-a"), "").replace(
                "[telegram]",
                "[storage]\ndatabase = \"/var/lib/x/q.sqlite3\"\n[telegram]",
            ),
            "database's folder",
        );
        // Their folder is, holds or sits in one of the owner's.
        for dir in ["/srv/project", "/srv/project/sub", "/srv"] {
            refused(cfg(&admin(7, dir, 4801, "otb-a"), ""), "owner's folders");
        }
        refused(
            cfg(
                &admin(7, "/srv/a/b/project", 4801, "otb-a"),
                "external_dirs = [\"/srv/a/b\"]",
            ),
            "owner's folders",
        );
        // Two admins share a folder, a port or a container.
        refused(
            cfg(
                &format!(
                    "{}{}",
                    admin(7, "/srv/a/project", 4801, "otb-a"),
                    admin(8, "/srv/a/project/x", 4802, "otb-b")
                ),
                "",
            ),
            "share a folder",
        );
        refused(
            cfg(
                &format!(
                    "{}{}",
                    admin(7, "/srv/a/project", 4801, "otb-a"),
                    admin(8, "/srv/b/project", 4801, "otb-b")
                ),
                "",
            ),
            "same opencode_url port",
        );
        refused(
            cfg(
                &format!(
                    "{}{}",
                    admin(7, "/srv/a/project", 4801, "otb-a"),
                    admin(8, "/srv/b/project", 4802, "otb-a")
                ),
                "",
            ),
            "same container",
        );
        // The owner's port, a non-loopback address, a bad container name.
        refused(
            cfg(&admin(7, "/srv/a/project", 49374, "otb-a"), ""),
            "owner's OpenCode port",
        );
        refused(
            cfg(
                &admin(7, "/srv/a/project", 4801, "otb-a").replace("127.0.0.1", "192.168.1.5"),
                "",
            ),
            "loopback",
        );
        refused(cfg(&admin(7, "/srv/a/project", 4801, "otb a; rm"), ""), "container");
        // No password, or the owner's, or another admin's.
        let no_pw = env(&[(BOT_TOKEN_ENV, "1:a")]);
        let err = Config::parse(&cfg(&admin(7, "/srv/a/project", 4801, "otb-a"), ""), &no_pw).unwrap_err();
        assert!(err.to_string().contains("opencode-password-7"), "{err}");
        let same = env(&[
            (BOT_TOKEN_ENV, "1:a"),
            (OPENCODE_PASSWORD_ENV, "pw"),
            ("OPENCODE_PASSWORD_7", "pw"),
        ]);
        let err = Config::parse(&cfg(&admin(7, "/srv/a/project", 4801, "otb-a"), ""), &same).unwrap_err();
        assert!(err.to_string().contains("is the owner's"), "{err}");
        let twins = env(&[
            (BOT_TOKEN_ENV, "1:a"),
            ("OPENCODE_PASSWORD_7", "pw"),
            ("OPENCODE_PASSWORD_8", "pw"),
        ]);
        let err = Config::parse(&cfg(&two, ""), &twins).unwrap_err();
        assert!(err.to_string().contains("same OpenCode password"), "{err}");
        // `watch` runs without credentials.
        let w = Config::parse_inner(&cfg(&two, ""), &no_pw, false, None).unwrap();
        assert_eq!(w.telegram.guests[0].opencode.password.expose(), "");
    }
}
