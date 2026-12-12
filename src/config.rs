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
    /// `[chat]` is accepted as another name for `[ollama]`.
    #[serde(default, alias = "chat")]
    ollama: OllamaFile,
}

/// `[ollama]` (or `[chat]`): the chat model that answers plain messages. Off unless `enabled = true`. It is a small
/// local Ollama model (`backend = "ollama"`, the default) or a model OpenCode serves (`backend = "opencode"`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OllamaFile {
    #[serde(default)]
    enabled: bool,
    /// `ollama` (default) or `opencode`.
    #[serde(default = "default_backend")]
    backend: String,
    /// Ollama only: the server's loopback URL.
    #[serde(default = "default_ollama_url")]
    url: String,
    /// Ollama: the model's name as `ollama list` shows it. OpenCode: `provider/model`, e.g.
    /// `zai-coding-plan/glm-5.3-flash`. Required when enabled.
    model: Option<String>,
    /// Extra instructions added after the built-in system prompt.
    system_prompt: Option<String>,
    /// Question-and-answer pairs remembered per person and chat; 0 remembers nothing.
    #[serde(default = "default_ollama_history")]
    history_turns: usize,
    #[serde(default = "default_ollama_timeout")]
    timeout_secs: u64,
    #[serde(default = "default_ollama_reply_tokens")]
    max_reply_tokens: u32,
    #[serde(default = "default_ollama_context")]
    context_tokens: u32,
    /// Let admins chat too. Off: an admin's plain messages keep going to OpenCode in their project.
    #[serde(default)]
    for_admins: bool,
    /// Let the owner's private chat use a few bridge tools (see README, "Chat assistant tools"). Off by default.
    #[serde(default)]
    tools: bool,
}

impl Default for OllamaFile {
    fn default() -> Self {
        Self {
            enabled: false,
            backend: default_backend(),
            url: default_ollama_url(),
            model: None,
            system_prompt: None,
            history_turns: default_ollama_history(),
            timeout_secs: default_ollama_timeout(),
            max_reply_tokens: default_ollama_reply_tokens(),
            context_tokens: default_ollama_context(),
            for_admins: false,
            tools: false,
        }
    }
}

fn default_backend() -> String {
    "ollama".into()
}
fn default_ollama_url() -> String {
    "http://127.0.0.1:11434".into()
}
fn default_ollama_history() -> usize {
    10
}
fn default_ollama_timeout() -> u64 {
    120
}
fn default_ollama_reply_tokens() -> u32 {
    1024
}
fn default_ollama_context() -> u32 {
    8192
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
    /// Which configured project a group is about (`"-100123" = "myproject"`): where the owner's chat assistant may
    /// dispatch read-only work asked for in that group. A group without an entry gets no dispatch.
    #[serde(default)]
    group_projects: std::collections::BTreeMap<String, String>,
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
    /// For admins: a project name from `[opencode.projects]` (or the default project's name).
    project: Option<String>,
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
    /// What runs the coding sessions: `claude_code` (the default; the `claude` CLI) or `opencode` (an OpenCode V2
    /// service at `url`).
    #[serde(default = "default_coding_backend")]
    backend: String,
    /// Claude Code backend: the command to run (a name on PATH or an absolute path).
    #[serde(default = "default_claude_command")]
    claude_command: String,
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
fn default_coding_backend() -> String {
    "claude_code".into()
}
fn default_claude_command() -> String {
    "claude".into()
}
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

/// Which program runs the coding sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// The `claude` CLI, behind a loopback service the bridge starts itself (`src/claude_code.rs`).
    ClaudeCode,
    /// An OpenCode V2 service at `opencode.url`.
    OpenCode,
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
    /// The local chat model for plain messages; none when `[ollama]` is off.
    pub ollama: Option<OllamaConfig>,
}

/// Who serves the chat model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatBackend {
    /// A local Ollama server.
    Ollama,
    /// The OpenCode service, through its stateless text generation (no session, no tools).
    OpenCode,
}

#[derive(Debug, Clone)]
pub struct OllamaConfig {
    pub backend: ChatBackend,
    /// Ollama: loopback URL of the server, without a trailing slash. Unused for OpenCode.
    pub url: String,
    /// The model as configured: an Ollama name, or `provider/model` for OpenCode.
    pub model: String,
    /// OpenCode: the model to call.
    pub opencode_model: Option<ModelRef>,
    pub system_prompt: Option<String>,
    pub history_turns: usize,
    pub timeout_secs: u64,
    pub max_reply_tokens: u32,
    pub context_tokens: u32,
    pub for_admins: bool,
    /// The owner's private chat may use the assistant tools (`bridge::chat_tools`).
    pub tools: bool,
}

#[derive(Debug, Clone)]
pub struct TelegramConfig {
    pub token: Secret,
    /// The owner: full control.
    pub allowed_user_id: i64,
    pub allowed_chat_ids: Vec<i64>,
    /// Group chat ID and the name and folder of the project that group is about (see `group_projects` in the example
    /// config). Only these groups get the chat assistant's dispatch tool.
    pub group_projects: Vec<(i64, String, PathBuf)>,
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
    /// Project name and directory; the guest's sessions always live here.
    pub project: (String, PathBuf),
    /// Providers the guest may use; any other model is refused.
    pub providers: Vec<String>,
    /// Starting model as `provider/model`.
    pub model: Option<String>,
    /// What build mode may do in this guest's sessions.
    pub build: BuildLevel,
    pub start_in_build: bool,
    pub external_dirs: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct OpenCodeConfig {
    pub backend: Backend,
    pub claude_command: String,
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

fn check_loopback(key: &str, url: &str) -> Result<()> {
    let parsed = url::Url::parse(url).with_context(|| format!("{key} {url:?} is not a valid URL"))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        bail!("{key} must use http or https");
    }
    let loopback = match parsed.host() {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => IpAddr::V4(ip).is_loopback(),
        Some(url::Host::Ipv6(ip)) => IpAddr::V6(ip).is_loopback(),
        None => false,
    };
    if !loopback {
        bail!(
            "{key} must point at a loopback address (127.0.0.1, ::1 or localhost); the bridge only talks to services on this machine"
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
        // `[chat]` and `[ollama]` are two names for one section: say so, rather than a bare "duplicate field".
        if let Ok(table) = text.parse::<toml::Table>()
            && table.contains_key("chat")
            && table.contains_key("ollama")
        {
            bail!(
                "the config has both [chat] and [ollama]; they are the same section (the newer name is [chat]), so keep only one"
            );
        }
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
        check_loopback("opencode.url", &file.opencode.url)?;
        let backend = match file.opencode.backend.as_str() {
            "claude_code" => Backend::ClaudeCode,
            "opencode" => Backend::OpenCode,
            other => bail!("opencode.backend must be \"claude_code\" or \"opencode\" (got {other:?})"),
        };
        if file.opencode.claude_command.trim().is_empty() || file.opencode.claude_command.contains('\0') {
            bail!("opencode.claude_command must not be empty");
        }
        let ollama = ollama_config(file.ollama)?;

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

        let mut group_projects = Vec::new();
        for (id, name) in &file.telegram.group_projects {
            let Ok(id) = id.trim().parse::<i64>() else {
                bail!("telegram.group_projects: {id:?} is not a chat ID");
            };
            if id >= 0 || !file.telegram.allowed_chat_ids.contains(&id) {
                bail!("telegram.group_projects: {id} must be a group listed in telegram.allowed_chat_ids");
            }
            let Some((n, dir)) = projects.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)) else {
                bail!("telegram.group_projects: no project named {name:?}");
            };
            group_projects.push((id, n.clone(), dir.clone()));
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
            let Some(project) = g.project else {
                bail!("telegram.users: admin {name} needs a project");
            };
            let Some((_, dir)) = projects.iter().find(|(n, _)| *n == project) else {
                bail!(
                    "telegram.users: {name}'s project {project:?} is not a configured project (known: {})",
                    projects.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", ")
                );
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
                project: (project.clone(), dir.clone()),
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

        Ok(Config {
            telegram: TelegramConfig {
                token,
                allowed_user_id: owner,
                allowed_chat_ids: file.telegram.allowed_chat_ids,
                group_projects,
                guests,
                api_base: file.telegram.api_base.trim_end_matches('/').to_string(),
                poll_timeout_secs: file.telegram.poll_timeout_secs,
                owner_name,
            },
            opencode: OpenCodeConfig {
                backend,
                claude_command: file.opencode.claude_command,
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
            ollama,
        })
    }
}

fn ollama_config(f: OllamaFile) -> Result<Option<OllamaConfig>> {
    if !f.enabled {
        return Ok(None);
    }
    let backend = match f.backend.trim() {
        "ollama" => ChatBackend::Ollama,
        "opencode" => ChatBackend::OpenCode,
        other => bail!("chat.backend must be \"ollama\" or \"opencode\" (got {other:?})"),
    };
    let model = f.model.as_deref().map(str::trim).unwrap_or_default().to_string();
    let well_formed = !model.is_empty()
        && model.chars().count() <= 100
        && !model.chars().any(|c| c.is_control() || c.is_whitespace());
    let mut opencode_model = None;
    match backend {
        ChatBackend::Ollama => {
            check_loopback("chat.url", &f.url)?;
            // Only a plain base URL: a path or query would break the request URLs, and a password would end up in `doctor`.
            let parsed = url::Url::parse(&f.url)?;
            if !matches!(parsed.path(), "" | "/")
                || parsed.query().is_some()
                || parsed.fragment().is_some()
                || !parsed.username().is_empty()
                || parsed.password().is_some()
            {
                bail!("chat.url must be just a scheme, host and port, like http://127.0.0.1:11434");
            }
            if !well_formed {
                bail!(
                    "chat.model is required when the chat model is enabled (a name as `ollama list` shows it, e.g. \"qwen3:4b\")"
                );
            }
        }
        ChatBackend::OpenCode => {
            // `provider/model`: the provider has no slash, the model id may.
            let parsed = well_formed
                .then(|| model.split_once('/'))
                .flatten()
                .filter(|(p, m)| !p.is_empty() && !m.is_empty());
            let Some((provider, id)) = parsed else {
                bail!(
                    "chat.model must be provider/model when chat.backend is \"opencode\" (e.g. \"zai-coding-plan/glm-5.3-flash\")"
                );
            };
            opencode_model = Some(ModelRef {
                provider_id: provider.to_string(),
                id: id.to_string(),
                variant: None,
            });
        }
    }
    if f.system_prompt.as_deref().is_some_and(|p| p.chars().count() > 2000) {
        bail!("chat.system_prompt must be at most 2000 characters");
    }
    if f.history_turns > 30 {
        bail!("chat.history_turns must be between 0 and 30");
    }
    if !(5..=600).contains(&f.timeout_secs) {
        bail!("chat.timeout_secs must be between 5 and 600");
    }
    if !(16..=4096).contains(&f.max_reply_tokens) {
        bail!("chat.max_reply_tokens must be between 16 and 4096");
    }
    if !(1024..=32768).contains(&f.context_tokens) || f.context_tokens < f.max_reply_tokens * 2 {
        bail!("chat.context_tokens must be between 1024 and 32768 and at least twice max_reply_tokens");
    }
    Ok(Some(OllamaConfig {
        backend,
        url: f.url.trim_end_matches('/').to_string(),
        model,
        opencode_model,
        system_prompt: f.system_prompt.map(|p| p.trim().to_string()).filter(|p| !p.is_empty()),
        history_turns: f.history_turns,
        timeout_secs: f.timeout_secs,
        max_reply_tokens: f.max_reply_tokens,
        context_tokens: f.context_tokens,
        for_admins: f.for_admins,
        tools: f.tools,
    }))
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
    fn the_coding_backend_is_claude_code_unless_the_config_says_opencode() {
        let e = env(&[(BOT_TOKEN_ENV, "1:a")]);
        let cfg = Config::parse(MINIMAL, &e).unwrap();
        assert_eq!(cfg.opencode.backend, Backend::ClaudeCode);
        assert_eq!(cfg.opencode.claude_command, "claude");
        let oc = MINIMAL.replace(
            "[opencode]",
            "[opencode]\nbackend = \"opencode\"\nclaude_command = \"/x/claude\"",
        );
        let cfg = Config::parse(&oc, &e).unwrap();
        assert_eq!(cfg.opencode.backend, Backend::OpenCode);
        assert_eq!(cfg.opencode.claude_command, "/x/claude");
        for bad in ["backend = \"codex\"", "claude_command = \"\""] {
            let t = MINIMAL.replace("[opencode]", &format!("[opencode]\n{bad}"));
            assert!(Config::parse(&t, &e).is_err(), "{bad}");
        }
    }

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
    fn the_chat_model_can_be_served_by_opencode_and_the_section_may_be_called_chat() {
        let e = env(&[(BOT_TOKEN_ENV, "1:a")]);
        let section = |name: &str, lines: &str| format!("{MINIMAL}\n[{name}]\nenabled = true\n{lines}\n");
        let on = section(
            "chat",
            "backend = \"opencode\"\nmodel = \"zai-coding-plan/glm-5.3-flash\"",
        );
        let o = Config::parse(&on, &e).unwrap().ollama.unwrap();
        assert_eq!(o.backend, ChatBackend::OpenCode);
        let m = o.opencode_model.unwrap();
        assert_eq!(
            (m.provider_id.as_str(), m.id.as_str()),
            ("zai-coding-plan", "glm-5.3-flash")
        );
        // The URL belongs to Ollama only: a non-loopback one is no problem here and isn't used.
        let other_url = section(
            "ollama",
            "backend = \"opencode\"\nmodel = \"p/m\"\nurl = \"http://example.com\"",
        );
        assert!(Config::parse(&other_url, &e).is_ok());
        // The default stays Ollama, and a model without a provider, an unknown backend and spaces are refused.
        let plain = section("ollama", "model = \"qwen3:4b\"");
        assert_eq!(
            Config::parse(&plain, &e).unwrap().ollama.unwrap().backend,
            ChatBackend::Ollama
        );
        for bad in [
            "model = \"glm\"",
            "model = \"/m\"",
            "model = \"p/\"",
            "model = \"p/m x\"",
        ] {
            let err = Config::parse(&section("ollama", &format!("backend = \"opencode\"\n{bad}")), &e)
                .unwrap_err()
                .to_string();
            assert!(err.contains("provider/model"), "{bad}: {err}");
        }
        let err = Config::parse(&section("ollama", "backend = \"cloud\"\nmodel = \"m\""), &e)
            .unwrap_err()
            .to_string();
        assert!(err.contains("chat.backend"), "{err}");
    }

    #[test]
    fn chat_is_the_section_name_and_ollama_still_works_but_not_both() {
        let e = env(&[(BOT_TOKEN_ENV, "1:a")]);
        let body = "enabled = true\nmodel = \"qwen3:4b\"\ntools = true\nfor_admins = true\n";
        let new = Config::parse(&format!("{MINIMAL}\n[chat]\n{body}"), &e)
            .unwrap()
            .ollama
            .unwrap();
        let old = Config::parse(&format!("{MINIMAL}\n[ollama]\n{body}"), &e)
            .unwrap()
            .ollama
            .unwrap();
        assert_eq!(
            (new.model.as_str(), new.tools, new.for_admins),
            ("qwen3:4b", true, true)
        );
        assert_eq!(
            (old.model.as_str(), old.tools, old.for_admins),
            ("qwen3:4b", true, true)
        );
        // Two sections would be ambiguous: refuse rather than pick one.
        let both = format!("{MINIMAL}\n[chat]\n{body}\n[ollama]\n{body}");
        let err = Config::parse(&both, &e).unwrap_err().to_string();
        assert!(err.contains("both [chat] and [ollama]"), "{err}");
        // Error messages name the new section.
        let err = Config::parse(&format!("{MINIMAL}\n[chat]\nenabled = true\n"), &e)
            .unwrap_err()
            .to_string();
        assert!(err.contains("chat.model"), "{err}");
    }

    #[test]
    fn the_chat_model_is_off_by_default_and_needs_a_model_when_on() {
        let e = env(&[(BOT_TOKEN_ENV, "1:a")]);
        assert!(Config::parse(MINIMAL, &e).unwrap().ollama.is_none());
        let off = format!("{MINIMAL}\n[ollama]\nmodel = \"m\"\n");
        assert!(
            Config::parse(&off, &e).unwrap().ollama.is_none(),
            "enabled = false stays off"
        );
        let no_model = format!("{MINIMAL}\n[ollama]\nenabled = true\n");
        let err = Config::parse(&no_model, &e).unwrap_err().to_string();
        assert!(err.contains("chat.model"), "{err}");
        let on = format!("{MINIMAL}\n[ollama]\nenabled = true\nmodel = \"qwen3:4b\"\n");
        let o = Config::parse(&on, &e).unwrap().ollama.unwrap();
        assert_eq!(o.url, "http://127.0.0.1:11434");
        assert_eq!(
            (o.model.as_str(), o.history_turns, o.for_admins),
            ("qwen3:4b", 10, false)
        );
    }

    #[test]
    fn the_chat_model_must_be_on_this_machine_and_its_limits_sane() {
        let e = env(&[(BOT_TOKEN_ENV, "1:a")]);
        let with = |lines: &str| format!("{MINIMAL}\n[ollama]\nenabled = true\nmodel = \"m\"\n{lines}\n");
        let err = Config::parse(&with("url = \"http://192.168.1.5:11434\""), &e)
            .unwrap_err()
            .to_string();
        assert!(err.contains("chat.url") && err.contains("loopback"), "{err}");
        assert!(Config::parse(&with("url = \"http://localhost:11434/\""), &e).is_ok());
        for bad in [
            "http://127.0.0.1:11434/api",
            "http://127.0.0.1:11434/?x=1",
            "http://u:p@127.0.0.1:11434",
        ] {
            assert!(Config::parse(&with(&format!("url = \"{bad}\"")), &e).is_err(), "{bad}");
        }
        for bad in [
            "history_turns = 31",
            "timeout_secs = 1",
            "max_reply_tokens = 5000",
            "context_tokens = 512",
            "max_reply_tokens = 4096\ncontext_tokens = 4096",
            "bogus = 1",
        ] {
            assert!(Config::parse(&with(bad), &e).is_err(), "{bad}");
        }
        let bad_model = format!("{MINIMAL}\n[ollama]\nenabled = true\nmodel = \"two words\"\n");
        assert!(Config::parse(&bad_model, &e).is_err());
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
    fn a_group_can_be_tied_to_a_configured_project() {
        let e = env(&[(BOT_TOKEN_ENV, "1:a")]);
        let with = |g: &str| {
            MINIMAL.replace(
                "allowed_user_id = 42",
                &format!("allowed_user_id = 42\nallowed_chat_ids = [-1001234]\ngroup_projects = {{ {g} }}"),
            )
        };
        let ok = Config::parse(&with("\"-1001234\" = \"Project\""), &e).unwrap();
        assert_eq!(
            ok.telegram.group_projects,
            vec![(-1001234, "project".to_string(), PathBuf::from("/srv/project"))]
        );
        assert!(Config::parse(MINIMAL, &e).unwrap().telegram.group_projects.is_empty());
        for (bad, why) in [
            ("\"-1001234\" = \"nope\"", "no project named"),
            ("\"-999\" = \"project\"", "allowed_chat_ids"),
            ("\"abc\" = \"project\"", "not a chat ID"),
        ] {
            let err = Config::parse(&with(bad), &e).unwrap_err().to_string();
            assert!(err.contains(why), "{bad}: {err}");
        }
    }

    #[test]
    fn group_chat_ids_must_be_negative() {
        let e = env(&[(BOT_TOKEN_ENV, "1:a")]);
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
            "allowed_user_id = 42\n[[telegram.users]]\nid = 7\nname = \"sam\"\nrole = \"admin\"\nproject = \"project\"\nproviders = [\"claude-agent\"]",
        );
        let g = &Config::parse(&with_guest, &e).unwrap().telegram.guests[0];
        assert_eq!((g.id, g.name.as_str(), g.project.0.as_str()), (7, "sam", "project"));
        assert_eq!(g.providers, ["claude-agent"]);
        assert!(Config::parse(&with_guest.replace("project = \"project\"", "project = \"nope\""), &e).is_err());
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
                "{MINIMAL}\n[[telegram.users]]\nid = 5\nname = \"x\"\nrole = \"admin\"\nproject = \"project\"\nproviders = [\"p\"]\n{extra}\n"
            )
        };
        let e = env(&[(BOT_TOKEN_ENV, "1:a")]);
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
}
