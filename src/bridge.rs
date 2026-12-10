//! The bridge itself: startup checks, the Telegram update handler and the queue worker.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::sync::Notify;
use tracing::{debug, error, info, warn};

use crate::config::{Config, ModelRef};
use crate::github;
use crate::opencode::{self, TurnResult};
use crate::store::{self, Prompt, State, Store};
use crate::telegram::{self, Update};

/// The command menu shown in Telegram when you type "/".
pub const COMMANDS: &[(&str, &str)] = &[
    ("ask", "Queue a prompt (handy in groups): /ask <prompt>"),
    ("btw", "Side question from the current context, kept out of history"),
    ("status", "Turn, queue, project, branch, session, model and bridge info"),
    ("queue", "List the running and waiting prompts"),
    ("cancel", "Drop a waiting prompt: /cancel <n>, or /cancel stuck"),
    ("stop", "Interrupt the current turn: /stop all for every session"),
    ("retry", "Run the last finished prompt again"),
    ("models", "List the available models: /models [filter]"),
    ("model", "Show or switch the model: /model <name>"),
    ("effort", "Show or set reasoning effort: /effort <level>"),
    ("mode", "Plan (read-only) or build: /mode [plan|build]"),
    ("compact", "Summarise the session's history to keep it small"),
    ("projects", "List the projects; tap one to switch"),
    ("project", "Show the current project, or switch: /project <name>"),
    ("undo", "Put back the files the last turn changed"),
    ("usage", "Tokens and cost, today and this week"),
    ("spawn", "Run a prompt or GitHub issue (#12) in a new session"),
    ("new", "Start a fresh session"),
    ("sessions", "List this project's sessions, or switch: /sessions <n>"),
    (
        "schedule",
        "Run a prompt later or repeatedly: /schedule daily 09:00 <prompt>",
    ),
    ("schedules", "List scheduled prompts"),
    ("unschedule", "Remove a schedule: /unschedule <n>"),
    ("dashboard", "Sessions, queue and recent errors in one message"),
    ("help", "What this bot can do"),
];

const HELP: &str = "Send any text to queue it as a prompt for OpenCode. In a group, use /ask <prompt>, \
mention the bot, or reply to one of its messages.\n\n\
/ask <prompt> - queue a prompt\n\
/btw <question> - side question from the session's current context; not added to its history\n\
/status - turn and queue, then project, branch, session, model and effort, and the bridge's version and uptime\n\
/queue - list the running and waiting prompts\n\
/cancel <n> - drop waiting prompt n from /queue; /cancel stuck - drop a running prompt OpenCode is no longer working on\n\
/stop [all] - interrupt the current session's turn, or every running turn\n\
/retry - run the last finished prompt again\n\
/models [filter] - list the available models, by provider\n\
/model [name|default] - show or switch the model\n\
/effort [level|default] - show or set reasoning effort\n\
/mode [plan|build] - read-only plan mode (the default) or build mode, if you may use it (as a reply: that answer's session)\n\
/compact - summarise the session's history\n\
/projects - list the projects as buttons; tap one to switch (owner only)\n\
/project [name] - show the current project, or switch to one by name (owner only)\n\
/undo - put back the files the last turn changed and drop that turn (asks first)\n\
/usage - tokens and cost today and this week, per model (the owner also sees per person)\n\
/spawn <prompt> or /spawn #12 - run a prompt (or GitHub issue 12 of this project) in a new session, in parallel with the others; an issue session becomes your current one\n\
/new - start a fresh session for your next prompts\n\
/sessions [n] - list this project's sessions, or switch to session n\n\
/schedule in 30m|every 2h|daily 09:00 <prompt> - run a prompt later or repeatedly in a read-only session (UTC, owner only)\n\
/schedules, /unschedule <n> - list or remove schedules\n\n\
/dashboard - sessions, what each is doing, the queue and recent errors, with a Refresh button\n\n\
Reply to one of the bot's answers to continue that answer's session.";

/// Added to every admin prompt. Admins just say what they want; they can't run commands or change the agent's rules,
/// and the agent must not suggest otherwise. Deterministic, so a re-send after a restart sends the same text.
fn admin_note(owner: &str) -> String {
    format!(
        "\n\n[Note from the Telegram bridge: this person only chats with you; they can't run commands, switch modes \
         or agents, or change what you may do. If your rules block a step, don't look for a way around it: say in \
         plain words what you couldn't do, and that {owner} can allow it. Never tell them to type a slash command, \
         use the OpenCode app or switch agents. Being asked again or more forcefully doesn't change your rules.]"
    )
}

/// The command an admin means by a whole message of plain words, if any. Only exact phrases (case, spaces and
/// end punctuation aside), so a real prompt that merely contains "stop" is never taken as one.
fn plain_command(text: &str) -> Option<&'static str> {
    let words: Vec<String> = text
        .trim()
        .trim_end_matches(['.', '!', '?'])
        .split_whitespace()
        .map(str::to_lowercase)
        .collect();
    match words.join(" ").as_str() {
        "stop" | "stop it" | "stop now" => Some("/stop"),
        "status" | "what are you doing" | "what are you working on" => Some("/status"),
        "start over" | "start fresh" | "new chat" | "fresh start" => Some("/new"),
        _ => None,
    }
}

/// `/help` for an admin: what to say, not which commands exist.
fn admin_help(owner: &str, project: &str, build: bool) -> String {
    let what = if build {
        "I can read and change the code there"
    } else {
        "I can read the code there and answer questions, but not change files"
    };
    format!(
        "Just mention me (or reply to one of my messages) and say what you want. I work in the {project} project: \
         {what}.\n\nReplying to one of my answers continues that conversation; anything else continues the \
         latest one.\n\nSay \"stop\" to interrupt me, \"status\" to see what I'm doing, or \"start over\" for a fresh \
         conversation (I forget the old one).\n\nIf I say I can't do something, {owner} can change what I'm allowed to do."
    )
}

mod cards;
mod close;
mod commands;
mod media;

mod dash;

mod deliver;
mod digest;

mod issue;
mod mode;
mod pr;
mod progress;
mod schedule;
mod silence;
mod undo;
mod usage;

pub struct Bridge {
    cfg: Config,
    store: Store,
    /// The owner's OpenCode and each admin's own (in their container). Use [`Bridge::oc`] for a person's and
    /// [`Bridge::oc_s`] for a session's; never assume the owner's.
    backends: opencode::Backends,
    tg: telegram::Client,
    wake: Notify,
    bot: std::sync::OnceLock<BotIdentity>,
    /// One lock per session, held while a prompt is handed over and while `/mode` switches it, so a switch
    /// can't land between the "is a turn running?" check and a prompt starting.
    session_locks: std::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// When this process started, for `/status`.
    started: std::time::Instant,
    /// Another GitHub CLI to run for issues instead of `gh` (a stub script in tests).
    gh: std::sync::OnceLock<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum Command<'a> {
    Prompt(&'a str),
    Ask(&'a str),
    Btw(&'a str),
    Status,
    Stop(&'a str),
    New,
    Spawn(&'a str),
    Undo,
    Usage,
    Issue(&'a str),
    Queue,
    Cancel(&'a str),
    Retry,
    Model(&'a str),
    Models(&'a str),
    Sessions(&'a str),
    Effort(&'a str),
    Schedule(&'a str),
    Schedules,
    Unschedule(&'a str),
    Dashboard,
    Mode(&'a str),
    Compact,
    Project(&'a str),
    Projects,
    Help,
    Unknown(&'a str),
}

fn parse_command(text: &str) -> Command<'_> {
    let trimmed = text.trim();
    let Some(rest) = trimmed.strip_prefix('/') else {
        return Command::Prompt(trimmed);
    };
    let (head, args) = match rest.find(char::is_whitespace) {
        Some(i) => (&rest[..i], rest[i..].trim()),
        None => (rest, ""),
    };
    // `/cmd@botname` is how Telegram addresses commands in menus.
    let name = head.split('@').next().unwrap_or(head);
    match name.to_ascii_lowercase().as_str() {
        "ask" => Command::Ask(args),
        "btw" => Command::Btw(args),
        "status" => Command::Status,
        "stop" => Command::Stop(args),
        "spawn" => Command::Spawn(args),
        "undo" => Command::Undo,
        "usage" => Command::Usage,
        "issue" => Command::Issue(args),
        "new" => Command::New,
        "queue" => Command::Queue,
        "cancel" => Command::Cancel(args),
        "retry" => Command::Retry,
        "model" => Command::Model(args),
        "models" => Command::Models(args),
        "sessions" | "session" => Command::Sessions(args),
        "effort" => Command::Effort(args),
        "schedule" => Command::Schedule(args),
        "schedules" => Command::Schedules,
        "unschedule" => Command::Unschedule(args),
        "dashboard" | "dash" => Command::Dashboard,
        "mode" => Command::Mode(args),
        "compact" => Command::Compact,
        "project" => Command::Project(args),
        "projects" => Command::Projects,
        "help" | "start" => Command::Help,
        _ => Command::Unknown(name),
    }
}

/// What to do with an incoming message.
#[derive(Debug, PartialEq, Eq)]
enum Intake {
    /// Handle this text (a group message has its @mention removed).
    Accept(String),
    /// From the allowed user in their private chat, but not text.
    NotText,
    /// From the allowed user in a group that isn't configured.
    UnknownGroup,
    /// A private message from someone who isn't allowed (their ID is logged, so the owner can add them).
    Stranger,
    Ignore,
}

/// A person allowed to use the bot: the owner, or an admin (`guest`) limited to one project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Who {
    pub id: i64,
    pub guest: Option<crate::config::Guest>,
}

impl Who {
    pub fn is_owner(&self) -> bool {
        self.guest.is_none()
    }

    /// A kv key for this person's state. The owner keeps the plain keys, as before multiple users.
    pub fn key(&self, base: &str) -> String {
        match self.guest {
            None => base.to_string(),
            Some(_) => format!("user:{}:{base}", self.id),
        }
    }

    /// Whether a prompt or reply row belongs to this person (rows without a user are the owner's).
    pub fn owns(&self, user_id: Option<i64>) -> bool {
        user_id.map_or(self.is_owner(), |u| u == self.id)
    }

    pub fn may_use(&self, provider: &str) -> bool {
        self.guest
            .as_ref()
            .is_none_or(|g| g.providers.iter().any(|p| p == provider))
    }
}

/// Who the bot is, from getMe.
#[derive(Debug, Clone)]
struct BotIdentity {
    id: i64,
    /// Lowercase, without the @.
    username: String,
}

/// Only the configured user is accepted: in their private chat with the bot, or in a configured
/// group. In a group the message must be meant for the bot: a command (not one addressed to
/// another bot), a message mentioning it, or a reply to one of its messages.
fn intake(msg: &telegram::Message, cfg: &crate::config::TelegramConfig, bot: Option<&BotIdentity>) -> Intake {
    let Some(from) = &msg.from else { return Intake::Ignore };
    if from.is_bot {
        return Intake::Ignore;
    }
    if from.id != cfg.allowed_user_id && !cfg.guests.iter().any(|g| g.id == from.id) {
        return if msg.chat.kind == "private" {
            Intake::Stranger
        } else {
            Intake::Ignore
        };
    }
    match msg.chat.kind.as_str() {
        "private" if msg.chat.id == from.id => match msg.text.as_ref().or(msg.caption.as_ref()) {
            Some(t) => Intake::Accept(t.clone()),
            None if msg.has_attachment() => Intake::Accept(String::new()),
            None => Intake::NotText,
        },
        "group" | "supergroup" => {
            if !cfg.allowed_chat_ids.contains(&msg.chat.id) {
                return Intake::UnknownGroup;
            }
            // A photo or file counts by its caption; one without a caption only as a reply to the bot.
            let body = msg.text.as_deref().or(msg.caption.as_deref());
            let Some(text) = body.or(msg.has_attachment().then_some("")).map(str::trim) else {
                return Intake::Ignore;
            };
            let name = bot.map(|b| b.username.as_str()).unwrap_or("");
            if let Some(rest) = text.strip_prefix('/') {
                let head = rest.split(char::is_whitespace).next().unwrap_or("");
                return match head.split_once('@') {
                    Some((_, target)) if !target.eq_ignore_ascii_case(name) => Intake::Ignore,
                    _ => Intake::Accept(text.to_string()),
                };
            }
            if !name.is_empty() {
                let mention = format!("@{name}");
                // ASCII lowercasing keeps byte offsets, so the index is valid in `text`.
                if let Some(i) = text.to_ascii_lowercase().find(&mention) {
                    let stripped = format!("{}{}", &text[..i], &text[i + mention.len()..]);
                    return Intake::Accept(stripped.trim().to_string());
                }
            }
            let replied_to_bot = msg
                .reply_to_message
                .as_ref()
                .and_then(|r| r.from.as_ref())
                .is_some_and(|u| Some(u.id) == bot.map(|b| b.id));
            if replied_to_bot {
                Intake::Accept(text.to_string())
            } else {
                Intake::Ignore
            }
        }
        _ => Intake::Ignore,
    }
}

/// Parse a `provider/model` label (model IDs may contain slashes; provider IDs don't).
fn parse_model_label(label: &str) -> Option<ModelRef> {
    let (provider, id) = label.split_once('/')?;
    (!provider.is_empty() && !id.is_empty()).then(|| ModelRef {
        provider_id: provider.to_string(),
        id: id.to_string(),
        variant: None,
    })
}

/// A new session ID in `who`'s namespace: an admin's start with `ses_telegram_u<id>_`, so the ID says whose
/// OpenCode the session lives in (see [`opencode::session_owner`]).
/// Whether an error came from OpenCode not answering (or answering 5xx/429), which may clear up on its own.
fn is_transient(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<opencode::Error>()
            .is_some_and(opencode::Error::is_transient)
    })
}

/// kv key prefix marking an admin's session whose ID is chosen but which their OpenCode doesn't have yet.
const NOT_CREATED: &str = "not_created:";

fn new_session_id(who: &Who) -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    match who.guest {
        None => format!("ses_telegram_{ms}"),
        Some(_) => format!("{}{}_{ms}", opencode::GUEST_SESSION_PREFIX, who.id),
    }
}

/// An error for a chat message: its cause chain, cut short so it always fits in one message.
fn schedule_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn short_error(e: &anyhow::Error) -> String {
    let text = format!("That failed: {e:#}");
    if text.chars().count() <= 600 {
        return text;
    }
    text.chars().take(599).collect::<String>() + "…"
}

fn format_reply(r: &TurnResult) -> String {
    match r.outcome.as_str() {
        "interrupted" if r.text.trim().is_empty() => "Stopped. The turn ended before it produced a reply.".into(),
        "interrupted" => format!("Stopped. Partial reply:\n\n{}", r.text),
        "failed" => {
            let why = r.error.as_deref().unwrap_or("unknown error");
            if r.text.trim().is_empty() {
                format!("The OpenCode turn failed: {why}")
            } else {
                format!("The OpenCode turn failed: {why}\n\nPartial reply:\n\n{}", r.text)
            }
        }
        _ if r.text.trim().is_empty() => "(OpenCode finished without a text reply.)".into(),
        _ => r.text.clone(),
    }
}

async fn backoff(attempt: &mut u32) {
    *attempt += 1;
    let secs = 2u64.saturating_pow((*attempt).min(5)).min(30);
    tokio::time::sleep(Duration::from_secs(secs)).await;
}

impl Bridge {
    pub fn new(cfg: Config, store: Store) -> Result<Arc<Self>> {
        let backends = opencode::Backends::new(&cfg)?;
        let tg = telegram::Client::new(&cfg.telegram)?;
        Ok(Arc::new(Self {
            cfg,
            store,
            backends,
            tg,
            wake: Notify::new(),
            bot: std::sync::OnceLock::new(),
            session_locks: Default::default(),
            started: std::time::Instant::now(),
            gh: std::sync::OnceLock::new(),
        }))
    }

    /// The GitHub CLI used for issues.
    fn gh(&self) -> &str {
        self.gh.get().map_or("gh", String::as_str)
    }

    /// Use a stub `gh` (tests only).
    #[cfg(test)]
    pub fn set_gh(&self, bin: &str) {
        let _ = self.gh.set(bin.to_string());
    }

    /// Check the bot token and the OpenCode connection, and make sure the session exists.
    /// Errors never include credentials.
    pub async fn startup_checks(&self) -> Result<()> {
        let me = self.tg.get_me().await.map_err(|e| match e.code() {
            Some(401) | Some(404) => {
                anyhow::anyhow!("Telegram rejected the bot token (check the telegram-bot-token credential)")
            }
            _ => anyhow::anyhow!("Telegram check failed: {e}"),
        })?;
        info!(bot = me.username.as_deref().unwrap_or("?"), "Telegram bot token OK");
        let _ = self.bot.set(BotIdentity {
            id: me.id,
            username: me.username.clone().unwrap_or_default().to_ascii_lowercase(),
        });
        if !self.cfg.telegram.allowed_chat_ids.is_empty() {
            info!(groups = ?self.cfg.telegram.allowed_chat_ids, "group chats enabled");
        }

        // Replace any command menu another program registered for this bot.
        if let Err(e) = self.tg.set_commands(COMMANDS).await {
            warn!("could not update the bot's command menu: {e}");
        }

        let hook = self
            .tg
            .get_webhook_info()
            .await
            .context("Telegram getWebhookInfo failed")?;
        if !hook.url.is_empty() {
            let host = url::Url::parse(&hook.url)
                .ok()
                .and_then(|u| u.host_str().map(str::to_string))
                .unwrap_or_else(|| "(unparseable)".into());
            bail!(
                "this bot already delivers updates to a webhook on {host}; long polling cannot run alongside it. \
                 Route updates from that handler to the bridge, or remove the webhook (deleteWebhook) if it is unused"
            );
        }

        // `list_agents` waits out the empty list a folder OpenCode is still loading answers with.
        let agents = self.list_agents_checked(&self.current_dir(&self.owner())?).await?;
        if !agents.iter().any(|a| a.id == self.cfg.opencode.agent) {
            let names: Vec<_> = agents.iter().map(|a| a.id.as_str()).collect();
            bail!(
                "OpenCode has no agent {:?}; available: {}",
                self.cfg.opencode.agent,
                names.join(", ")
            );
        }
        let owner = self.owner();
        let dir = self.current_dir(&owner)?;
        info!(url = %self.cfg.opencode.url, dir = %dir, "OpenCode connection OK");

        let session = self.ensure_session(&owner).await?;
        // Prompts queued by a version without parallel sessions belong to the current session.
        self.store.bind_unbound(&session)?;
        self.apply_model(&owner, &session, &dir).await?;
        for g in &self.cfg.telegram.guests {
            info!(user = g.id, name = %g.name, project = %g.project.0, "admin allowed");
        }
        Ok(())
    }

    async fn list_agents_checked(&self, dir: &str) -> Result<Vec<opencode::AgentInfo>> {
        self.backends.owner().list_agents(dir).await.map_err(|e| {
            if e.is_unauthorized() {
                anyhow::anyhow!(
                    "OpenCode rejected the credentials, or needs a password and none was configured. OpenCode always \
                     has one: show it with `opencode service get password` and store it as the opencode-password \
                     credential (see README)"
                )
            } else {
                anyhow::anyhow!("OpenCode check at {} failed: {e}", self.cfg.opencode.url)
            }
        })
    }

    #[cfg(test)]
    pub(crate) fn pending_count_for_test(&self) -> usize {
        self.store.pending().unwrap().len()
    }

    #[cfg(test)]
    pub(crate) fn current_session_for_test(&self, user: i64) -> Option<String> {
        let who = self.who(user)?;
        self.store.get(&who.key(store::KEY_SESSION)).ok().flatten()
    }

    #[cfg(test)]
    pub(crate) async fn close_session_for_test(&self, who: &Who, session: &str) -> String {
        self.close_session(who, session).await.unwrap()
    }

    #[cfg(test)]
    pub(crate) fn config_permissions(&self) -> Vec<opencode::PermissionRule> {
        self.cfg.opencode.permissions.clone()
    }

    #[cfg(test)]
    pub(crate) fn set_current_session_for_test(&self, user: i64, session: &str) {
        let who = self.who(user).unwrap();
        self.store.set(&who.key(store::KEY_SESSION), session).unwrap();
    }

    /// `who`'s OpenCode: the owner's own, or an admin's in their container.
    pub(crate) fn oc(&self, who: &Who) -> &opencode::Client {
        self.backends.of_user(Some(who.id))
    }

    /// The OpenCode `session` lives in, from its ID. Only use it for a session that [`Bridge::fits`] the person
    /// acting on it (or one the owner acts on for someone, such as `/stop all`).
    pub(crate) fn oc_s(&self, session: &str) -> &opencode::Client {
        self.backends.of_session(session)
    }

    /// Whether `session` is in `who`'s namespace. An admin's sessions live in their own OpenCode and the owner's in
    /// the owner's, so a session ID from anywhere else (an old reply, a list their OpenCode made up) is refused.
    pub(crate) fn fits(&self, who: &Who, session: &str) -> bool {
        match opencode::session_owner(session) {
            opencode::SessionOwner::Owner => who.is_owner(),
            opencode::SessionOwner::Guest(id) => !who.is_owner() && id == who.id,
            opencode::SessionOwner::Nobody => false,
        }
    }

    /// The lock that orders `/mode` switches and prompt hand-overs on one session.
    pub(crate) fn session_lock(&self, session: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.session_locks.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(locks.entry(session.to_string()).or_default())
    }

    /// The person behind a Telegram user ID, if they may use the bot.
    pub(crate) fn who(&self, id: i64) -> Option<Who> {
        let t = &self.cfg.telegram;
        if id == t.allowed_user_id {
            return Some(Who { id, guest: None });
        }
        t.guests.iter().find(|g| g.id == id).map(|g| Who {
            id,
            guest: Some(g.clone()),
        })
    }

    /// The owner, for work that belongs to nobody in particular (startup, old queued prompts).
    pub(crate) fn owner(&self) -> Who {
        Who {
            id: self.cfg.telegram.allowed_user_id,
            guest: None,
        }
    }

    /// The model `who`'s sessions should use: their `/model` override, else (for an admin) their configured
    /// model or the owner's when its provider is allowed, else the configured model; plus their `/effort`.
    /// For an admin this never returns a model outside their providers.
    async fn wanted_model(&self, who: &Who, dir: &str) -> Result<Option<ModelRef>> {
        let chosen = match self.store.get(&who.key(store::KEY_MODEL))? {
            Some(label) => parse_model_label(&label),
            None => None,
        };
        let mut want = match &who.guest {
            None => chosen.or_else(|| self.cfg.opencode.model.clone()),
            Some(g) => {
                let allowed = |m: &ModelRef| g.providers.contains(&m.provider_id);
                let owner = Box::pin(self.wanted_model(&self.owner(), dir)).await?;
                let fallback = match chosen
                    .filter(allowed)
                    .or_else(|| g.model.as_deref().and_then(parse_model_label))
                    .or(owner.map(|m| ModelRef { variant: None, ..m }).filter(allowed))
                {
                    Some(m) => Some(m),
                    // Nothing set: the first model OpenCode lists from an allowed provider.
                    None => self
                        .oc(who)
                        .list_models(dir)
                        .await?
                        .into_iter()
                        .find(|m| g.providers.contains(&m.provider_id))
                        .map(|m| ModelRef {
                            provider_id: m.provider_id.clone(),
                            id: m.ref_id().to_string(),
                            variant: None,
                        }),
                };
                if fallback.is_none() {
                    bail!("none of the providers {} has a model available", g.providers.join(", "));
                }
                fallback
            }
        };
        if let (Some(m), Some(effort)) = (want.as_mut(), self.store.get(&who.key(store::KEY_EFFORT))?) {
            m.variant = Some(effort);
        }
        Ok(want)
    }

    /// Pin the wanted model on the session (also on a session created before it was chosen),
    /// or log which default model OpenCode will use.
    async fn apply_model(&self, who: &Who, session: &str, dir: &str) -> Result<()> {
        let Some(want) = self.wanted_model(who, dir).await? else {
            if let Some(effort) = self.store.get(&who.key(store::KEY_EFFORT))? {
                // Effort without a chosen model: keep the session's own model, change its variant.
                if let Some(mut m) = self.session_model(session, dir).await? {
                    m.variant = Some(effort);
                    self.oc_s(session)
                        .set_model(session, &m)
                        .await
                        .context("cannot set the session model")?;
                }
                return Ok(());
            }
            match self.oc(who).default_model(dir).await {
                Ok(Some(m)) => info!(model = %m.label(), "no model configured; OpenCode's default applies"),
                Ok(None) => warn!("no model configured and OpenCode reports no default model"),
                Err(e) => warn!("cannot read OpenCode's default model: {e}"),
            }
            return Ok(());
        };
        let models = self
            .oc(who)
            .list_models(dir)
            .await
            .context("cannot list OpenCode models")?;
        if !models.iter().any(|m| m.matches(&want)) {
            if self.store.get(&who.key(store::KEY_MODEL))?.is_some() {
                warn!(model = %format!("{}/{}", want.provider_id, want.id), "the /model choice is no longer available; using the configured model");
                self.store.delete(&who.key(store::KEY_MODEL))?;
                self.store.delete(&who.key(store::KEY_EFFORT))?;
                return Box::pin(self.apply_model(who, session, dir)).await;
            }
            let mut names: Vec<_> = models.iter().map(|m| m.label()).collect();
            names.sort();
            names.dedup();
            bail!(
                "OpenCode has no model {}/{} available; available models: {}",
                want.provider_id,
                want.id,
                names.join(", ")
            );
        }
        self.oc_s(session)
            .set_model(session, &want)
            .await
            .context("cannot set the session model")?;
        info!(model = %format!("{}/{}", want.provider_id, want.id), effort = want.variant.as_deref().unwrap_or("default"), "session model set");
        Ok(())
    }

    /// The model the session uses now, falling back to OpenCode's default.
    async fn session_model(&self, session: &str, dir: &str) -> Result<Option<ModelRef>> {
        if let Some(m) = self.oc_s(session).get_session(session).await?.model {
            return Ok(Some(ModelRef {
                provider_id: m.provider_id,
                id: m.id,
                variant: m.variant.filter(|v| v != "default"),
            }));
        }
        Ok(self.oc_s(session).default_model(dir).await?.map(|m| ModelRef {
            provider_id: m.provider_id.clone(),
            id: m.ref_id().to_string(),
            variant: None,
        }))
    }

    /// The project directory `who` works in: an admin's fixed project, else the owner's current one.
    fn current_dir(&self, who: &Who) -> Result<String> {
        if let Some(g) = &who.guest {
            return Ok(g.project.1.to_string_lossy().into_owned());
        }
        let projects = &self.cfg.opencode.projects;
        if let Some(dir) = self.store.get(store::KEY_PROJECT)?
            && projects.iter().any(|(_, d)| d.to_string_lossy() == dir)
        {
            return Ok(dir);
        }
        Ok(self.cfg.opencode.project_dir.to_string_lossy().into_owned())
    }

    async fn create_session(&self, who: &Who, dir: &str) -> Result<String> {
        self.create_session_with_id(who, dir, &new_session_id(who)).await
    }

    async fn create_session_with_id(&self, who: &Who, dir: &str, id: &str) -> Result<String> {
        self.create_session_inner(who, dir, id, self.starts_in_build(who)).await
    }

    /// A session that starts read-only whatever the person's settings: schedules and sessions seeded with text
    /// written by others (a GitHub issue).
    async fn create_plan_session_with_id(&self, who: &Who, dir: &str, id: &str) -> Result<String> {
        self.create_session_inner(who, dir, id, false).await
    }

    async fn create_session_inner(&self, who: &Who, dir: &str, id: &str, build: bool) -> Result<String> {
        let o = &self.cfg.opencode;
        let model = self.wanted_model(who, dir).await?;
        let (agent, rules) = if build {
            (mode::BUILD_AGENT, self.build_rules(who, who.build_level()))
        } else {
            (o.agent.as_str(), o.permissions.clone())
        };
        let info = self
            .oc(who)
            .create_session(dir, id, agent, model.as_ref(), &rules, who.id)
            .await
            .context("cannot create OpenCode session")?;
        info!(session = %info.id, user = who.id, "created OpenCode session");
        Ok(info.id)
    }

    async fn ensure_session(&self, who: &Who) -> Result<String> {
        let dir = self.current_dir(who)?;
        let project_key = who.key(store::KEY_PROJECT);
        if self.store.get(&project_key)?.as_deref() != Some(dir.as_str()) {
            // First start, the project list changed, or an admin was given another project:
            // the stored session may belong elsewhere.
            if self.store.get(&project_key)?.is_some() {
                self.store.delete(&who.key(store::KEY_SESSION))?;
            }
            self.store.set(&project_key, &dir)?;
        }
        if let Some(id) = self
            .store
            .get(&who.key(store::KEY_SESSION))?
            .filter(|id| self.fits(who, id))
        {
            match self.oc_s(&id).get_session(&id).await {
                Ok(_) => {
                    info!(session = %id, user = who.id, "using persisted OpenCode session");
                    return Ok(id);
                }
                Err(e) if e.is_not_found() => {
                    warn!(session = %id, "persisted session no longer exists; creating a new one")
                }
                Err(e) => return Err(e).context("cannot read the persisted OpenCode session"),
            }
        }
        let id = self.create_session(who, &dir).await?;
        self.store.set(&who.key(store::KEY_SESSION), &id)?;
        self.store.set(&who.key(&store::session_key(&dir)), &id)?;
        Ok(id)
    }

    fn current_session(&self, who: &Who) -> Result<String> {
        self.store
            .get(&who.key(store::KEY_SESSION))?
            // An admin's session from before they had their own container lives in the owner's OpenCode: a button
            // tap must not reach it, even before their next message replaces it.
            .filter(|id| self.fits(who, id))
            .context("no session yet (startup checks did not run, or this user has not sent a prompt)")
    }

    /// An admin's first message gets them a session, and a new project assignment a new one. A session their
    /// OpenCode no longer has is created again under the same ID by the worker ([`Bridge::guest_session_ready`]), so
    /// an admin who never types a command isn't stuck with a deleted one. When their container doesn't answer, only the ID is chosen and the worker creates the session before its first
    /// prompt ([`Bridge::guest_session_ready`]), so a message sent while it is down is still saved.
    async fn ensure_guest_session(&self, who: &Who) -> Result<()> {
        if who.is_owner() {
            return Ok(());
        }
        let dir = self.current_dir(who)?;
        let same_project = self.store.get(&who.key(store::KEY_PROJECT))?.as_deref() == Some(dir.as_str());
        // A session from before they had their own container lives in the owner's OpenCode: it doesn't fit.
        let stored = self
            .store
            .get(&who.key(store::KEY_SESSION))?
            .filter(|id| self.fits(who, id));
        // Their OpenCode isn't asked here: this runs on the poll loop, and a container that hangs would hold up
        // everyone. The worker re-creates a session their OpenCode no longer has ([`Bridge::guest_session_ready`]).
        let keep = stored.is_some() && same_project;
        if !keep {
            let id = new_session_id(who);
            match self.create_session_with_id(who, &dir, &id).await {
                Ok(_) => {}
                Err(e) if is_transient(&e) => {
                    warn!(session = %id, user = who.id, "an admin's OpenCode isn't answering; their session is created later: {e:#}");
                    self.store.set(&format!("{NOT_CREATED}{id}"), "1")?;
                }
                Err(e) => return Err(e),
            }
            self.store.set(&who.key(store::KEY_PROJECT), &dir)?;
            self.store.set(&who.key(store::KEY_SESSION), &id)?;
            self.store.set(&who.key(&store::session_key(&dir)), &id)?;
        }
        Ok(())
    }

    /// Before an admin's prompt runs: make sure its session exists in their OpenCode (creating it with their rules
    /// and model if not), waiting while their container doesn't answer. `Ok(false)`: the prompt can't run and has been
    /// failed with a reply.
    async fn guest_session_ready(&self, who: &Who, p: &Prompt, session: &str) -> Result<bool> {
        let mut attempt = 0;
        loop {
            let err = match self.oc_s(session).get_session(session).await {
                Ok(info) => {
                    // A reply to an answer from a project they no longer have.
                    let dir = self.current_dir(who)?;
                    if info.location.map(|l| l.directory).as_deref() == Some(dir.as_str()) {
                        return Ok(true);
                    }
                    let text = "That answer is from a project you no longer work in. Send your message again \
                                without replying to it.";
                    self.store.finish(p.id, State::Failed, Some(text))?;
                    self.reply(p.chat_id, Some(p.tg_message_id), text).await;
                    return Ok(false);
                }
                Err(e) if e.is_not_found() => {
                    let dir = self.current_dir(who)?;
                    match self.create_session_with_id(who, &dir, session).await {
                        Ok(_) => {
                            self.store.delete(&format!("{NOT_CREATED}{session}"))?;
                            return Ok(true);
                        }
                        Err(e) => e,
                    }
                }
                Err(e) => e.into(),
            };
            if !is_transient(&err) {
                let text = format!("Could not start the session: {err:#}");
                self.store.finish(p.id, State::Failed, Some(&text))?;
                self.reply(p.chat_id, Some(p.tg_message_id), &short_error(&anyhow::anyhow!(text)))
                    .await;
                return Ok(false);
            }
            warn!(user = who.id, "an admin's OpenCode isn't answering: {err:#}");
            self.container_down(p).await;
            backoff(&mut attempt).await;
            // They may have said "stop" (which drops waiting prompts) while it was down.
            if !self
                .store
                .pending()?
                .iter()
                .any(|q| q.id == p.id && q.state == State::Queued)
            {
                return Ok(false);
            }
        }
    }

    /// The session a new prompt goes to, and the person's current one. A reply to one of the bot's answers
    /// (`reply_to`) continues that answer's session.
    async fn prompt_session(&self, who: &Who, chat: i64, reply_to: Option<i64>) -> Result<(String, String)> {
        let routed = match reply_to {
            Some(r) => self.store.reply_session(chat, r, who.id, who.is_owner())?,
            None => None,
        }
        .filter(|s| self.fits(who, s));
        // An admin's OpenCode isn't asked here (this runs on the poll loop): the worker checks that the session is in
        // their current project before the prompt runs ([`Bridge::guest_session_ready`]).
        let current = self.current_session(who)?;
        Ok((routed.unwrap_or(current.clone()), current))
    }

    /// Tell the person a stored prompt is queued (`what` names its files, if any), unless a redelivered
    /// update already finished.
    #[allow(clippy::too_many_arguments)]
    async fn ack_queued(
        &self,
        who: &Who,
        chat: i64,
        mid: Option<i64>,
        q: &store::Enqueued,
        session: &str,
        current: &str,
        what: &str,
    ) -> Result<()> {
        if !q.duplicate || matches!(q.prompt.state, State::Queued | State::Active) {
            let place = match q.ahead {
                0 => "Nothing ahead of it.".to_string(),
                1 => "1 prompt ahead of it.".to_string(),
                n => format!("{n} prompts ahead of it."),
            };
            let ack = if session == current {
                format!("Queued{what}. {place}")
            } else {
                format!("Queued{what} in {}. {place}", self.session_label(session).await)
            };
            let sent = self.reply(chat, mid, &ack).await;
            self.store.record_replies(chat, &sent, session, who.id)?;
            // Remembered so the notice can be deleted once the answer is delivered (`deliver::forget_acks`).
            if self.cfg.opencode.delete_acks && !sent.is_empty() {
                let ids: Vec<String> = sent.iter().map(i64::to_string).collect();
                self.store.set(&deliver::ack_key(q.prompt.id), &ids.join(","))?;
            }
        }
        Ok(())
    }

    /// Long-poll Telegram forever, handing each update to [`Self::handle_update`].
    pub async fn poll(self: &Arc<Self>) -> Result<()> {
        let mut offset = match self.store.get(store::KEY_OFFSET)? {
            Some(v) => v.parse::<i64>().unwrap_or(0),
            None => self.skip_backlog().await?,
        };
        let mut attempt = 0;
        loop {
            let updates = match self.tg.get_updates(offset).await {
                Ok(u) => {
                    attempt = 0;
                    u
                }
                Err(e) if e.code() == Some(409) => {
                    bail!("another consumer is already polling or a webhook is set for this bot: {e}")
                }
                Err(e) => {
                    warn!("getUpdates failed: {e}");
                    backoff(&mut attempt).await;
                    continue;
                }
            };
            for update in updates {
                let id = update.update_id;
                // Run it as its own task so a panic is contained: a bug triggered by one message must not
                // crash-loop the bot on the redelivered update. A panicked update is logged and skipped.
                let me = self.clone();
                match tokio::spawn(async move { me.handle_update(update).await }).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        // The update stays unacknowledged, so Telegram delivers it again.
                        error!(update_id = id, "handling update failed: {e:#}");
                        backoff(&mut attempt).await;
                        break;
                    }
                    Err(e) => error!(update_id = id, "handling update panicked; skipping it: {e}"),
                }
                offset = id + 1;
            }
            // One write per batch (each is a disk sync). A crash inside a batch redelivers its updates; the
            // queue's update IDs make that harmless.
            self.store.set(store::KEY_OFFSET, &offset.to_string())?;
        }
    }

    /// On the very first start, don't run prompts that piled up before the bridge existed.
    async fn skip_backlog(&self) -> Result<i64> {
        let mut offset = 0;
        loop {
            let pending = self.tg.get_updates_now(offset).await?;
            let Some(last) = pending.last() else { break };
            offset = last.update_id + 1;
        }
        if offset > 0 {
            info!("skipped updates sent before the bridge's first start");
        }
        self.store.set(store::KEY_OFFSET, &offset.to_string())?;
        Ok(offset)
    }

    pub async fn handle_update(self: &Arc<Self>, update: Update) -> Result<()> {
        if let Some(cq) = update.callback_query {
            // A tap that switches the project or the session stays on the poll loop, like `/project` and
            // `/sessions <n>`: a prompt that arrives right after it must go to where the tap switched to.
            if cq
                .data
                .as_deref()
                .is_some_and(|d| d.starts_with("c:j:") || d.starts_with("c:s:"))
            {
                self.handle_callback(cq).await;
                return Ok(());
            }
            // Others run off the poll loop, so a slow tap never holds up other messages.
            let this = Arc::clone(self);
            tokio::spawn(async move { this.handle_callback(cq).await });
            return Ok(());
        }
        let Some(msg) = update.message else { return Ok(()) };
        let text = match intake(&msg, &self.cfg.telegram, self.bot.get()) {
            Intake::Accept(t) if media::is_media(&msg) => {
                return self.take_media(update.update_id, &msg, Some(t)).await;
            }
            Intake::Accept(t) => t,
            // A video or voice part of an album refuses the whole album.
            Intake::NotText if msg.media_group_id.is_some() => {
                return self.take_media(update.update_id, &msg, Some(String::new())).await;
            }
            Intake::NotText => {
                let text = media::refusal(&msg);
                self.reply(msg.chat.id, Some(msg.message_id), &text).await;
                return Ok(());
            }
            // An album part without the caption can still belong to an album meant for the bot.
            Intake::Ignore if msg.media_group_id.is_some() => {
                return self.take_media(update.update_id, &msg, None).await;
            }
            Intake::UnknownGroup => {
                // The chat ID isn't secret; logging it is how the owner finds it for the config.
                info!(
                    chat_id = msg.chat.id,
                    "ignored your message in a group that is not configured; add this chat_id to telegram.allowed_chat_ids to use the bot there"
                );
                return Ok(());
            }
            Intake::Stranger => {
                // User IDs aren't secret; logging one is how the owner adds a person. No message text.
                info!(
                    user_id = msg.from.as_ref().map(|u| u.id),
                    username = msg.from.as_ref().and_then(|u| u.username.as_deref()).unwrap_or(""),
                    "ignored a private message from someone not allowed; add their user_id under [[telegram.users]] to let them in"
                );
                return Ok(());
            }
            Intake::Ignore => {
                debug!(chat_type = %msg.chat.kind, "ignored a message not meant for the bridge");
                return Ok(());
            }
        };
        let Some(who) = msg.from.as_ref().and_then(|u| self.who(u.id)) else {
            return Ok(());
        };
        // Admins don't use commands: a message that is only "stop", "status" or "start over" does that, for them.
        let text = match &who.guest {
            Some(_) => plain_command(&text).map(str::to_string).unwrap_or(text),
            None => text,
        };
        // Commands that only look things up (some call OpenCode, which can be slow) and /stop run off the poll loop, so
        // they never hold up the messages after them, and /stop is never stuck behind a slow /status.
        if matches!(
            parse_command(&text),
            Command::Status | Command::Usage | Command::Dashboard | Command::Queue | Command::Stop(_)
        ) {
            let this = Arc::clone(self);
            let update_id = update.update_id;
            let task = tokio::spawn(async move {
                if let Err(e) = this.run_dispatch(update_id, &msg, &who, &text).await {
                    warn!("handling a command failed: {e:#}");
                }
            });
            // Tests look at the result straight after handing the update over.
            if cfg!(test) {
                let _ = task.await;
            }
            return Ok(());
        }
        self.run_dispatch(update.update_id, &msg, &who, &text).await
    }

    async fn run_dispatch(
        self: &Arc<Self>,
        update_id: i64,
        msg: &telegram::Message,
        who: &Who,
        text: &str,
    ) -> Result<()> {
        let chat = msg.chat.id;
        let mid = Some(msg.message_id);
        match self.dispatch(update_id, msg, who, text).await {
            Ok(()) => Ok(()),
            // A storage failure is retried: the update stays unacknowledged and comes back.
            Err(e) if e.chain().any(|c| c.is::<rusqlite::Error>()) => Err(e),
            // Anything else (OpenCode down, no usable model, …) is reported, and the update counts as handled,
            // so one failing message never holds up the ones after it.
            Err(e) => {
                warn!(user = who.id, "handling a message failed: {e:#}");
                self.reply_only(chat, mid, &short_error(&e)).await;
                Ok(())
            }
        }
    }

    async fn dispatch(self: &Arc<Self>, update_id: i64, msg: &telegram::Message, who: &Who, text: &str) -> Result<()> {
        let chat = msg.chat.id;
        let mid = Some(msg.message_id);
        let command = parse_command(text);
        if !who.is_owner()
            && let Command::Project(_)
            | Command::Projects
            | Command::Spawn(_)
            | Command::Issue(_)
            | Command::Schedule(_)
            | Command::Schedules
            | Command::Unschedule(_) = command
        {
            let text = format!("Only {} can do that.", self.cfg.telegram.owner_name);
            self.reply_only(chat, mid, &text).await;
            return Ok(());
        }
        self.ensure_guest_session(who).await?;
        match command {
            Command::Prompt("") => {}
            Command::Ask("") => self.reply_only(chat, mid, "Usage: /ask <prompt>").await,
            Command::Prompt(prompt) | Command::Ask(prompt) => {
                let reply_to = msg.reply_to_message.as_ref().map(|r| r.message_id);
                let (session, current) = self.prompt_session(who, chat, reply_to).await?;
                // Persist first, then acknowledge.
                let q = self
                    .store
                    .enqueue(update_id, chat, msg.message_id, prompt, &session, who.id)?;
                self.ack_queued(who, chat, mid, &q, &session, &current, "").await?;
                self.wake.notify_one();
            }
            Command::Issue(arg) => {
                let text = self.issue_cmd(who, update_id, chat, msg.message_id, arg).await?;
                if let Some(text) = text {
                    self.reply_only(chat, mid, &text).await;
                }
            }
            Command::Spawn("") => self.reply_only(chat, mid, "Usage: /spawn <prompt>").await,
            Command::Spawn(prompt) if github::issue_number(prompt).is_some() => {
                let text = self.issue_cmd(who, update_id, chat, msg.message_id, prompt).await?;
                if let Some(text) = text {
                    self.reply_only(chat, mid, &text).await;
                }
            }
            Command::Spawn(prompt) => {
                let dir = self.current_dir(who)?;
                // The session ID is derived from the update, so a redelivered update reuses it.
                let session = format!("ses_telegram_spawn_{}", update_id);
                self.create_session_with_id(who, &dir, &session).await?;
                let q = self
                    .store
                    .enqueue(update_id, chat, msg.message_id, prompt, &session, who.id)?;
                if !q.duplicate || matches!(q.prompt.state, State::Queued | State::Active) {
                    let sent = self
                        .reply(
                            chat,
                            mid,
                            "Started a new session for this; it runs alongside the others. \
                             Reply to its answer to follow up there.",
                        )
                        .await;
                    self.store.record_replies(chat, &sent, &session, who.id)?;
                }
                self.wake.notify_one();
            }
            Command::Undo => self.undo_card(who, chat, mid).await?,
            Command::Usage => {
                let text = self.usage_text(who, msg.chat.kind == "private").await?;
                self.reply(chat, mid, &text).await;
            }
            Command::Status => {
                let text = self.status_text(who, msg.chat.kind == "private").await?;
                self.reply(chat, mid, &text).await;
            }
            Command::Stop(arg) => {
                // A reply to one of a session's messages picks that session.
                let picked = match &msg.reply_to_message {
                    Some(r) => self.store.reply_session(chat, r.message_id, who.id, who.is_owner())?,
                    None => None,
                };
                let text = if who.is_owner() {
                    self.stop(who, arg, picked).await?
                } else {
                    self.admin_stop(who, arg, picked).await?
                };
                self.reply(chat, mid, &text).await;
            }
            Command::New => {
                let text = self.new_session(who).await?;
                self.reply(chat, mid, &text).await;
            }
            Command::Btw("") => self.reply_only(chat, mid, "Usage: /btw <question>").await,
            Command::Btw(question) => {
                // Off the main queue and off the update loop.
                let this = Arc::clone(self);
                let question = question.to_string();
                let who = who.clone();
                tokio::spawn(async move {
                    let text = this.btw(&who, &question, chat).await;
                    this.reply_markdown(chat, mid, &text).await;
                });
            }
            Command::Queue => {
                let text = self.queue_text(who).await?;
                self.reply(chat, mid, &text).await;
            }
            Command::Cancel(arg) => {
                let text = if arg.trim().eq_ignore_ascii_case("stuck") {
                    self.cancel_stuck(who).await?
                } else {
                    self.cancel(who, arg)?
                };
                self.reply(chat, mid, &text).await;
            }
            Command::Retry => {
                let text = self.retry(who, update_id, chat, msg.message_id).await?;
                self.reply(chat, mid, &text).await;
            }
            Command::Model(arg) => {
                let text = self.model_cmd(who, arg).await;
                self.reply(chat, mid, &text).await;
            }
            Command::Sessions("") => self.sessions_card(who, chat, mid).await?,
            Command::Sessions(arg) => {
                let text = self.sessions_cmd(who, arg).await;
                self.reply(chat, mid, &text).await;
            }
            Command::Models("") => self.models_card(who, chat, mid).await?,
            Command::Models(arg) => {
                let text = self.models_cmd(who, arg).await;
                self.reply(chat, mid, &text).await;
            }
            Command::Effort("") => self.effort_card(who, chat, mid).await?,
            Command::Effort(arg) => {
                let text = self.effort_cmd(who, arg).await;
                self.reply(chat, mid, &text).await;
            }
            Command::Mode(arg) => {
                // A reply to one of a session's messages picks that session, as with /stop.
                let picked = match &msg.reply_to_message {
                    Some(r) => self.store.reply_session(chat, r.message_id, who.id, who.is_owner())?,
                    None => None,
                };
                self.mode_cmd(who, chat, mid, arg, picked).await?
            }
            Command::Schedule(args) => {
                let text = self.schedule_cmd(who, chat, msg.message_id, args)?;
                self.reply_only(chat, mid, &text).await;
            }
            Command::Schedules => {
                let text = self.schedules_text(who)?;
                self.reply_only(chat, mid, &text).await;
            }
            Command::Unschedule(arg) => {
                let text = self.unschedule(who, arg)?;
                self.reply_only(chat, mid, &text).await;
            }
            Command::Dashboard => self.dashboard_card(who, chat, mid).await?,
            Command::Compact => {
                let text = self.compact(who, update_id).await;
                self.reply(chat, mid, &text).await;
            }
            Command::Projects => self.projects_card(who, chat, mid).await?,
            Command::Project(arg) => {
                let text = self.project_cmd(who, arg).await;
                self.reply(chat, mid, &text).await;
            }
            Command::Help => match &who.guest {
                None => self.reply_only(chat, mid, HELP).await,
                Some(g) => {
                    let text = admin_help(&self.cfg.telegram.owner_name, &g.project.0, self.starts_in_build(who));
                    self.reply_only(chat, mid, &text).await
                }
            },
            Command::Unknown(name) if who.is_owner() => {
                self.reply(chat, mid, &format!("Unknown command /{name}.\n\n{HELP}"))
                    .await;
            }
            Command::Unknown(_) => {
                self.reply(
                    chat,
                    mid,
                    "I don't know that one. Just tell me in plain words what you want.",
                )
                .await;
            }
        }
        Ok(())
    }

    /// Send model output, rendering its Markdown.
    /// Send Markdown; returns the IDs of the messages sent (none on failure, which is logged).
    async fn reply_markdown(&self, chat: i64, reply_to: Option<i64>, text: &str) -> Vec<i64> {
        self.tg.send_markdown(chat, text, reply_to).await.unwrap_or_else(|e| {
            error!("sending a Telegram message failed: {e}");
            Vec::new()
        })
    }

    /// Send plain text; returns the IDs of the messages sent (none on failure, which is logged).
    async fn reply(&self, chat: i64, reply_to: Option<i64>, text: &str) -> Vec<i64> {
        self.tg.send_text(chat, text, reply_to).await.unwrap_or_else(|e| {
            error!("sending a Telegram message failed: {e}");
            Vec::new()
        })
    }

    async fn reply_only(&self, chat: i64, reply_to: Option<i64>, text: &str) {
        self.reply(chat, reply_to, text).await;
    }

    /// A short name for a session: its title (OpenCode names it after the first prompt), else its ID.
    async fn session_label(&self, session: &str) -> String {
        match self.oc_s(session).get_session(session).await {
            Ok(info) => match info.title.as_deref().map(str::trim) {
                Some(t) if !t.is_empty() => format!("\u{201c}{}\u{201d}", commands::preview(t)),
                _ => "a new session".into(),
            },
            Err(_) => session.to_string(),
        }
    }

    async fn status_text(&self, who: &Who, private: bool) -> Result<String> {
        let pending = self.visible_pending(who)?;
        let session = self.current_session(who)?;
        let running = match self.oc_s(&session).is_running(&session).await {
            Ok(r) => Some(r),
            Err(e) => {
                warn!("cannot read OpenCode activity: {e}");
                None
            }
        };
        let mine = |p: &&Prompt| p.session_id.as_deref() == Some(session.as_str());
        let active = pending.iter().filter(mine).any(|p| p.state == State::Active);
        let waiting = pending.iter().filter(mine).filter(|p| p.state == State::Queued).count();
        let turn = match (active, running) {
            (_, Some(true)) => "A turn is running.",
            (true, Some(false)) => "A prompt is being handed to OpenCode.",
            (true, None) => "A prompt is active (OpenCode is unreachable right now).",
            (false, _) => "No turn is running.",
        };
        let waiting = match waiting {
            0 => "No prompts waiting.".to_string(),
            1 => "1 prompt waiting.".to_string(),
            n => format!("{n} prompts waiting."),
        };
        let mode = self.mode_line(who, &session).await;
        let about = self.status_details(who, &session, running.is_some(), private).await;
        let mut text = format!("{turn} {waiting}\n{mode}\n\n{about}");
        // Other sessions with work, in the order they started.
        let mut others: Vec<(String, bool, usize)> = Vec::new();
        for p in pending.iter().filter(|p| !mine(p)) {
            let id = p.session_id.clone().unwrap_or_default();
            let i = match others.iter().position(|(s, _, _)| *s == id) {
                Some(i) => i,
                None => {
                    others.push((id, false, 0));
                    others.len() - 1
                }
            };
            match p.state {
                State::Active => others[i].1 = true,
                _ => others[i].2 += 1,
            }
        }
        if !others.is_empty() {
            text.push_str(&format!(
                "\n\nOther sessions (up to {} run at once):",
                self.cfg.opencode.max_parallel
            ));
            for (id, active, waiting) in &others {
                let state = if *active { "running" } else { "waiting for a slot" };
                let more = if *waiting > 0 && *active {
                    format!(", {waiting} waiting")
                } else {
                    String::new()
                };
                text.push_str(&format!("\n• {}: {state}{more}", self.session_label(id).await));
            }
        }
        Ok(text)
    }

    /// The details under `/status`: who you are, the project, branch, session, model and the bridge itself. An admin
    /// gets only their own project and session, and never a folder path. The folder path and the open PR are shown
    /// only to the owner in their private chat: in a group everyone can read the answer.
    async fn status_details(&self, who: &Who, session: &str, opencode_ok: bool, private: bool) -> String {
        let full = who.is_owner() && private;
        let dir = self.current_dir(who).unwrap_or_default();
        let mut lines = Vec::new();
        let role = match &who.guest {
            None => "owner".to_string(),
            Some(g) => match g.build {
                crate::config::BuildLevel::None => format!("{} (admin, plan only)", g.name),
                crate::config::BuildLevel::Edits => format!("{} (admin, build: edits)", g.name),
                crate::config::BuildLevel::Full => format!("{} (admin, build: full)", g.name),
            },
        };
        lines.push(format!("👤 You: {role}"));
        let project = match &who.guest {
            Some(g) => g.project.0.clone(),
            None => {
                let name = self
                    .cfg
                    .opencode
                    .projects
                    .iter()
                    .find(|(_, d)| d.to_string_lossy() == dir)
                    .map(|(n, _)| n.clone());
                match (name, full) {
                    (Some(n), true) => format!("{n} ({dir})"),
                    (Some(n), false) => n,
                    (None, true) => dir.clone(),
                    (None, false) => "(not one of the named projects)".into(),
                }
            }
        };
        lines.push(format!("📁 Project: {project}"));
        let path = std::path::Path::new(&dir);
        // Never run git in an admin's folder: their container can write its `.git/config`, and git would run what
        // it names as the bridge's user.
        if who.is_owner()
            && let Some(branch) = crate::github::current_branch(path).await
        {
            let mut line = format!("🌿 Branch: {branch}");
            // Asking GitHub is the owner's business (`gh` is logged in as them), and it is slow, so it is capped.
            if full
                && let Ok(Ok(Some(url))) =
                    tokio::time::timeout(Duration::from_secs(5), crate::github::open_pr_of_current_branch(path)).await
            {
                line.push_str(&format!(" · open PR {url}"));
            }
            lines.push(line);
        }
        if opencode_ok && let Ok(info) = self.oc_s(session).get_session(session).await {
            let title = info
                .title
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map_or_else(|| "(untitled)".to_string(), commands::preview);
            let short: String = session.chars().take(16).collect();
            let mut line = format!("💬 Session: {title} [{short}]");
            if let Some(t) = &info.time {
                line.push_str(&format!(" · active {}", commands::ago(commands::now_ms(), t.updated)));
            }
            lines.push(line);
        }
        if opencode_ok && let Ok(Some(m)) = self.session_model(session, &dir).await {
            let effort = self
                .store
                .get(&who.key(store::KEY_EFFORT))
                .ok()
                .flatten()
                .or(m.variant.clone())
                .unwrap_or_else(|| "default".into());
            lines.push(format!("🧠 Model: {}/{} · effort {effort}", m.provider_id, m.id));
        }
        let up = self.started.elapsed().as_secs();
        let uptime = match up {
            0..=3599 => format!("{}m", up / 60),
            3600..=86_399 => format!("{}h {}m", up / 3600, up % 3600 / 60),
            _ => format!("{}d {}h", up / 86_400, up % 86_400 / 3600),
        };
        lines.push(format!(
            "⚙️ Bridge v{}, up {uptime} · OpenCode {}",
            env!("CARGO_PKG_VERSION"),
            if opencode_ok { "connected" } else { "unreachable" }
        ));
        lines.join("\n")
    }

    async fn stop(&self, who: &Who, arg: &str, picked: Option<String>) -> Result<String> {
        let active: Vec<Prompt> = self
            .visible_pending(who)?
            .into_iter()
            .filter(|p| p.state == State::Active)
            .collect();
        if active.is_empty() {
            return Ok("Nothing is running.".into());
        }
        let current = self.current_session(who)?;
        let targets: Vec<String> = if arg.trim().eq_ignore_ascii_case("all") {
            active.iter().filter_map(|p| p.session_id.clone()).collect()
        } else if let Some(s) = picked {
            if !active.iter().any(|p| p.session_id.as_deref() == Some(s.as_str())) {
                return Ok("That session isn't running anything.".into());
            }
            vec![s]
        } else if active.iter().any(|p| p.session_id.as_deref() == Some(current.as_str())) {
            vec![current]
        } else if let [only] = active.as_slice() {
            only.session_id.clone().into_iter().collect()
        } else {
            return Ok(format!(
                "{} sessions are running, none of them the current one. Use /stop all, or reply /stop to one of that session's messages.",
                active.len()
            ));
        };
        let mut stopped = 0;
        for session in &targets {
            match self.oc_s(session).interrupt(session).await {
                Ok(true) => stopped += 1,
                Ok(false) => {}
                Err(e) => return Ok(format!("Could not stop the turn: {e}")),
            }
        }
        Ok(match stopped {
            0 => "OpenCode had no running turn to stop.".into(),
            1 => "Stopping the turn. That session's next prompt starts once OpenCode confirms it has ended.".into(),
            n => format!("Stopping {n} turns."),
        })
    }

    /// An admin's "stop" means "don't do it": drop their own waiting prompts first (so the next one doesn't start once
    /// the turn ends), then interrupt their running turn.
    async fn admin_stop(&self, who: &Who, arg: &str, picked: Option<String>) -> Result<String> {
        let mut dropped = 0;
        for p in self.visible_pending(who)? {
            if p.state == State::Queued && self.store.cancel_queued(p.id)? {
                dropped += 1;
            }
        }
        let stopped = self.stop(who, arg, picked).await?;
        Ok(match dropped {
            0 => stopped,
            1 => format!("Dropped your waiting message. {stopped}"),
            n => format!("Dropped your {n} waiting messages. {stopped}"),
        })
    }

    async fn new_session(&self, who: &Who) -> Result<String> {
        let dir = self.current_dir(who)?;
        let id = self.create_session(who, &dir).await?;
        self.store.set(&who.key(store::KEY_SESSION), &id)?;
        self.store.set(&who.key(&store::session_key(&dir)), &id)?;
        // An admin's new session is in their own project with their configured rules, like their first one, and
        // they only hear about their own queue.
        let busy = if who.is_owner() {
            let c = self.store.counts()?;
            c.active || c.waiting > 0
        } else {
            !self.visible_pending(who)?.is_empty()
        };
        Ok(if busy && !who.is_owner() {
            "Started a fresh session. Your earlier conversation is still working; say \"stop\" to drop it.".into()
        } else if busy {
            "Started a fresh session for your next prompts. Prompts already queued stay in their sessions.".into()
        } else {
            "Started a fresh session.".into()
        })
    }

    async fn btw(&self, who: &Who, question: &str, chat: i64) -> String {
        let session = match self.current_session(who) {
            Ok(s) => s,
            Err(e) => return format!("/btw failed: {e}"),
        };
        let running = match self.oc_s(&session).is_running(&session).await {
            Ok(r) => r,
            Err(e) => return format!("/btw failed: {e}"),
        };
        if running && !self.cfg.opencode.btw_during_turn {
            return "/btw is temporarily unavailable while a turn is running.".into();
        }
        // An admin's /btw runs on the session's model; if the owner has since narrowed their providers, don't use it.
        if !who.is_owner() {
            match self.oc_s(&session).get_session(&session).await {
                Ok(info) if info.model.as_ref().is_none_or(|m| who.may_use(&m.provider_id)) => {}
                Ok(_) => {
                    return "/btw: this session's model is no longer one you may use. Send a prompt to refresh it."
                        .into();
                }
                Err(e) => return format!("/btw failed: {e}"),
            }
        }
        self.tg.send_typing(chat).await;
        match self.oc_s(&session).generate(&session, question).await {
            Ok(text) if text.trim().is_empty() => "btw: (no answer)".into(),
            Ok(text) => format!("btw: {text}"),
            Err(e) if running => {
                warn!("/btw during a running turn failed: {e}");
                "/btw is temporarily unavailable while a turn is running.".into()
            }
            Err(e) => format!("/btw failed: {e}"),
        }
    }

    /// Process the queue forever. Each session runs its prompts one at a time, in arrival order; up to
    /// `opencode.max_parallel` sessions run at once in each OpenCode (the owner's, and each admin's own), so an admin's
    /// busy or stopped container never holds up anyone else.
    pub async fn work(self: &Arc<Self>) -> Result<()> {
        let mut running: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut tasks: tokio::task::JoinSet<(String, Result<()>)> = tokio::task::JoinSet::new();
        loop {
            if let Err(e) = self.run_due_schedules(schedule_now()).await {
                warn!("running due schedules failed: {e:#}");
            }
            if let Err(e) = self.maybe_send_digest(schedule_now()).await {
                warn!("morning digest failed: {e:#}");
            }
            for p in self.store.runnable()? {
                let session = match &p.session_id {
                    Some(s) => s.clone(),
                    None => self.current_session(&self.owner())?,
                };
                let backend = opencode::session_owner(&session);
                let busy = running.iter().filter(|s| opencode::session_owner(s) == backend).count();
                if busy >= self.cfg.opencode.max_parallel {
                    continue;
                }
                if !running.insert(session.clone()) {
                    continue;
                }
                let this = Arc::clone(self);
                tasks.spawn(async move {
                    let r = this.process(p, &session).await;
                    (session, r)
                });
            }
            // Wake for new prompts, or as soon as a session finishes so its next prompt starts at once.
            tokio::select! {
                Some(done) = tasks.join_next(), if !tasks.is_empty() => match done {
                    Ok((session, r)) => {
                        running.remove(&session);
                        r?;
                    }
                    Err(e) => bail!("a session worker panicked: {e}"),
                },
                _ = self.wake.notified() => {}
                _ = tokio::time::sleep(Duration::from_secs(30)) => {}
            }
        }
    }

    async fn process(&self, mut p: Prompt, session: &str) -> Result<()> {
        let session = session.to_string();
        let Some(who) = p.user_id.map_or(Some(self.owner()), |u| self.who(u)) else {
            // Its sender was removed from the config since it was queued.
            info!(prompt = p.id, "dropping a prompt from someone no longer allowed");
            self.store
                .finish(p.id, State::Cancelled, Some("sender no longer allowed"))?;
            return Ok(());
        };
        if let Some(saved) = self.saved_answer(&p) {
            // The turn finished before a restart; only delivery is left.
            return self.deliver(&p, &saved).await;
        }
        // A prompt only ever runs in its own person's OpenCode (for example one queued before they had their own
        // container, bound to a session in the owner's OpenCode, is not run there).
        if !self.fits(&who, &session) {
            let text = "This message was queued for a session that is no longer yours to use. Please send it again.";
            self.store.finish(p.id, State::Failed, Some(text))?;
            self.reply(p.chat_id, Some(p.tg_message_id), text).await;
            return Ok(());
        }
        if !who.is_owner() && p.state == State::Queued && !self.guest_session_ready(&who, &p, &session).await? {
            return Ok(());
        }
        if !who.is_owner() && p.state == State::Queued {
            // The owner may have narrowed this admin's providers since the session got its model.
            let dir = self.current_dir(&who)?;
            match self.session_model(&session, &dir).await {
                Ok(Some(m)) if who.may_use(&m.provider_id) => {}
                Ok(_) => {
                    if let Err(e) = self.apply_model(&who, &session, &dir).await {
                        let text = format!("Could not set a model you may use: {e:#}");
                        self.store.finish(p.id, State::Failed, Some(&text))?;
                        self.reply(p.chat_id, Some(p.tg_message_id), &short_error(&anyhow::anyhow!(text)))
                            .await;
                        return Ok(());
                    }
                }
                Err(e) => warn!("cannot read the session model: {e:#}"),
            }
        }
        // Hold the session's lock from the mode check until the prompt is marked active, so `/mode` can't
        // switch the session in between (it takes the same lock and then sees the active prompt).
        let lock = self.session_lock(&session);
        let guard = lock.lock().await;
        // The session's mode must match what its person may do now (the owner may have narrowed it).
        // A prompt resumed after a restart was already handed over, so it only needs the mode for the hint.
        let build = if p.state == State::Queued {
            match self.reconcile_mode(&who, &session).await {
                Ok(b) => b,
                Err(e) => {
                    let text = format!("Could not check the session's mode: {e:#}");
                    self.store.finish(p.id, State::Failed, Some(&text))?;
                    self.reply(p.chat_id, Some(p.tg_message_id), &short_error(&anyhow::anyhow!(text)))
                        .await;
                    return Ok(());
                }
            }
        } else {
            self.is_build(&session).await.unwrap_or(true)
        };
        if p.state == State::Queued {
            self.store.mark_active(p.id, &session)?;
            p.state = State::Active;
        }
        drop(guard);
        info!(prompt = p.id, resumed = p.submitted, "processing prompt");
        // A build session may also work in its person's extra folders; say which, so the agent doesn't put a
        // worktree somewhere its rules block. Deterministic, so a re-send after a restart sends the same text.
        if build && !session.starts_with(schedule::SCHEDULE_SESSION_PREFIX) {
            p.text.push_str(&mode::folders_note(self.extra_dirs(&who)));
        }
        // Admins only chat: they don't use commands, so the agent must not send them to one.
        if !who.is_owner() {
            p.text.push_str(&admin_note(&self.cfg.telegram.owner_name));
        }

        let files = match self.prompt_files(&p) {
            Ok(f) => f,
            Err(e) => {
                let text = format!("Could not read the prompt's files: {e:#}");
                self.store.finish(p.id, State::Failed, Some(&text))?;
                self.reply(p.chat_id, Some(p.tg_message_id), &text).await;
                return Ok(());
            }
        };
        // Kept across restarts: a turn resumed after a restart still started when it first did.
        let start_key = format!("turn_start:{}", p.id);
        let recorded_start = self.store.get(&start_key)?.and_then(|v| v.parse::<i64>().ok());
        // A turn that was already started before a restart may have ended while the bridge was down.
        let resumed = recorded_start.is_some();
        let turn_started_ms = match recorded_start {
            Some(t) => t,
            None => {
                let t = store::now_ms();
                self.store.set(&start_key, &t.to_string())?;
                t
            }
        };
        // When the session's first turn started: new files older than that are leftovers a PR never includes.
        let since_key = format!("session_since:{session}");
        if self.store.get(&since_key)?.is_none() {
            self.store.set(&since_key, &turn_started_ms.to_string())?;
        }
        let submitted = self.submit(&p, &session, &files).await;
        // Files can be large; don't hold them for the whole turn (a re-send reads them again).
        drop(files);
        if let Err(e) = submitted {
            let text = format!("Could not hand the prompt to OpenCode: {e}");
            self.store.finish(p.id, State::Failed, Some(&e.to_string()))?;
            self.reply(p.chat_id, Some(p.tg_message_id), &text).await;
            return Ok(());
        }

        // Telegram clears "typing…" after about 5 seconds, so keep renewing it while the turn runs.
        let typing = {
            let tg = self.tg.clone();
            let chat = p.chat_id;
            tokio::spawn(async move {
                loop {
                    tg.send_typing(chat).await;
                    tokio::time::sleep(Duration::from_secs(4)).await;
                }
            })
        };
        let result = self.wait_for_turn(&p, &session).await;
        typing.abort();
        let mut text = format_reply(&result);
        if !build
            && !session.starts_with(schedule::SCHEDULE_SESSION_PREFIX)
            && who.build_level() != crate::config::BuildLevel::None
            && mode::asks_for_build(&text)
        {
            text = format!("{text}\n\n{}", mode::BUILD_HINT);
        }
        // Name the session when its answer could be mistaken for another session's.
        let others_busy = self
            .store
            .pending()?
            .iter()
            .any(|o| o.session_id.as_deref() != Some(session.as_str()));
        let current = self.current_session(&who).unwrap_or_default();
        if others_busy || current != session {
            text = format!("🧵 {}\n\n{text}", self.session_label(&session).await);
        }
        let saved = deliver::Saved {
            text,
            failed: result.outcome == "failed",
            error: result.error.clone(),
            session: session.clone(),
            user: p.user_id.unwrap_or(self.cfg.telegram.allowed_user_id),
        };
        // Save before sending, so a restart resumes delivery instead of running or sending it again.
        self.save_answer(&p, &saved)?;
        info!(prompt = p.id, outcome = %result.outcome, "turn finished");
        // What a later /undo needs to check that undoing is safe (owner's build turns only).
        if build && who.is_owner() && !resumed {
            self.record_turn(&session, &p, turn_started_ms).await;
        }
        let delivered = self.deliver(&p, &saved).await;
        if build && result.outcome == "succeeded" && delivered.is_ok() {
            let since = self
                .store
                .get(&since_key)
                .ok()
                .flatten()
                .and_then(|v| v.parse::<i64>().ok())
                .unwrap_or(turn_started_ms);
            self.offer_pr(&who, p.chat_id, &session, &p.text, since).await;
        }
        delivered
    }

    /// An admin's container isn't answering: tell them, and the owner, once until it answers again. Their prompts stay
    /// saved and run when it is back; nobody else waits for it (each OpenCode has its own parallel slots).
    async fn container_down(&self, p: &Prompt) {
        let Some(Who { guest: Some(g), .. }) = p.user_id.and_then(|u| self.who(u)) else {
            return;
        };
        let key = format!("offline_notice:{}", g.id);
        if !matches!(self.store.get(&key), Ok(None)) || self.store.set(&key, "1").is_err() {
            return;
        }
        self.reply(
            p.chat_id,
            Some(p.tg_message_id),
            "Your workspace isn't answering right now. Your message is saved and will run as soon as it's back.",
        )
        .await;
        let c = &g.opencode.container;
        self.reply(
            self.cfg.telegram.allowed_user_id,
            None,
            &format!(
                "{}'s container ({c}) isn't answering. Their messages are saved and run once it's back. To restart it: \
                 systemctl --user restart {c}",
                g.name
            ),
        )
        .await;
    }

    fn container_answers(&self, p: &Prompt) {
        if let Some(u) = p.user_id
            && u != self.cfg.telegram.allowed_user_id
        {
            let _ = self.store.delete(&format!("offline_notice:{u}"));
        }
    }

    /// Submit once. After a restart, check OpenCode first; the message ID makes a resubmission a no-op anyway.
    async fn submit(&self, p: &Prompt, session: &str, files: &[serde_json::Value]) -> Result<(), opencode::Error> {
        let mut attempt = 0;
        loop {
            let res = async {
                if p.submitted
                    && self
                        .oc_s(session)
                        .get_message(session, &p.oc_message_id)
                        .await?
                        .is_some()
                {
                    return Ok(());
                }
                self.oc_s(session)
                    .prompt(session, &p.oc_message_id, &p.text, files)
                    .await
            }
            .await;
            match res {
                Ok(()) => {
                    if !p.submitted
                        && let Err(e) = self.store.mark_submitted(p.id)
                    {
                        error!("cannot record submission: {e:#}");
                    }
                    self.container_answers(p);
                    return Ok(());
                }
                Err(e) if e.is_transient() => {
                    warn!("submitting prompt {} failed, retrying: {e}", p.id);
                    self.container_down(p).await;
                    backoff(&mut attempt).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    async fn wait_for_turn(&self, p: &Prompt, session: &str) -> TurnResult {
        let mut attempt = 0;
        let mut idle_polls = 0u32;
        let secs = self.cfg.opencode.progress_after_secs;
        let mut progress = progress::Progress::new(
            (secs > 0).then(|| Duration::from_secs(secs)),
            p.chat_id,
            p.tg_message_id,
        );
        let limit = self.cfg.opencode.silence_alert_secs;
        let mut silence = silence::Silence::new(
            (limit > 0).then(|| Duration::from_secs(limit)),
            std::time::Instant::now(),
        );
        let mut alert: Option<i64> = None;
        // Wake often enough to refresh progress and to notice a stall; otherwise wait long.
        let mut poll = Duration::from_secs(300);
        if secs > 0 {
            poll = poll.min(Duration::from_secs(4));
        }
        if limit > 0 {
            poll = poll.min(Duration::from_secs((limit / 3).clamp(1, 20)));
        }
        let mut idle_since: Option<std::time::Instant> = None;
        let result = loop {
            let step: Result<Option<TurnResult>, opencode::Error> = async {
                // `/cancel stuck`: the owner of this prompt gave up on it.
                if self.store.get(&cancel_key(p.id)).ok().flatten().is_some() {
                    return Ok(Some(TurnResult {
                        outcome: "failed".into(),
                        text: String::new(),
                        error: Some("dropped with /cancel stuck".into()),
                    }));
                }
                let after = self.oc_s(session).messages_after(session, &p.oc_message_id).await?;
                if let Some(after) = &after {
                    if let Some(r) = opencode::turn_result(after) {
                        return Ok(Some(r));
                    }
                    progress.update(&self.tg, after).await;
                }
                let print = after.as_deref().map_or(0, silence::fingerprint);
                match silence.observe(print, std::time::Instant::now()) {
                    silence::Step::Alert(quiet) => {
                        alert = self
                            .tg
                            .send_plain(
                                p.chat_id,
                                &silence::alert_text(
                                    quiet,
                                    p.user_id.is_none_or(|u| u == self.cfg.telegram.allowed_user_id),
                                ),
                                Some(p.tg_message_id),
                            )
                            .await
                            .ok();
                    }
                    silence::Step::Resumed => {
                        if let Some(id) = alert.take() {
                            let _ = self.tg.delete_message(p.chat_id, id).await;
                        }
                    }
                    silence::Step::Nothing => {}
                }
                if self.oc_s(session).is_running(session).await? {
                    idle_polls = 0;
                    idle_since = None;
                    // A timeout just means "still running".
                    match self.oc_s(session).wait_idle(session, poll).await {
                        Ok(()) => {}
                        Err(opencode::Error::Transport(_)) => {}
                        Err(e) => return Err(e),
                    }
                } else {
                    idle_polls += 1;
                    // Idle for this long with no end of turn: OpenCode lost the prompt (killed mid-turn, history
                    // compacted, too long a history to find it). Don't hold a session slot for ever.
                    let stuck = self.cfg.opencode.stuck_after_secs;
                    if stuck > 0
                        && idle_since.get_or_insert_with(std::time::Instant::now).elapsed() > Duration::from_secs(stuck)
                    {
                        return Ok(Some(TurnResult {
                            outcome: "failed".into(),
                            text: String::new(),
                            error: Some("OpenCode stopped working on this prompt and never reported an end".into()),
                        }));
                    }
                    // Idle but no result: the prompt may still sit in the inbox (for example after an
                    // OpenCode restart). Re-sending it with the same ID is a no-op that also wakes the agent.
                    if idle_polls.is_multiple_of(30) {
                        match self.prompt_files(p) {
                            Ok(files) => {
                                self.oc_s(session)
                                    .prompt(session, &p.oc_message_id, &p.text, &files)
                                    .await?
                            }
                            Err(e) => warn!("cannot read the files of prompt {} to re-send it: {e:#}", p.id),
                        }
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                Ok(None)
            }
            .await;
            match step {
                Ok(Some(r)) => break r,
                Ok(None) => attempt = 0,
                Err(e) if e.is_not_found() => {
                    break TurnResult {
                        outcome: "failed".into(),
                        text: String::new(),
                        error: Some(format!("the session or prompt disappeared from OpenCode ({e})")),
                    };
                }
                Err(e) => {
                    warn!("waiting for prompt {} failed, retrying: {e}", p.id);
                    backoff(&mut attempt).await;
                }
            }
        };
        progress.finish(&self.tg).await;
        // The turn is over, so a stall warning is out of date.
        if let Some(id) = alert.take() {
            let _ = self.tg.delete_message(p.chat_id, id).await;
        }
        result
    }
}

/// The key that marks a prompt as dropped by `/cancel stuck`.
pub(super) fn cancel_key(prompt: i64) -> String {
    format!("cancel:{prompt}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_commands() {
        assert_eq!(parse_command("hello there"), Command::Prompt("hello there"));
        assert_eq!(parse_command("  /btw what is x?  "), Command::Btw("what is x?"));
        assert_eq!(parse_command("/btw"), Command::Btw(""));
        assert_eq!(parse_command("/status@my_bot"), Command::Status);
        assert_eq!(parse_command("/STOP"), Command::Stop(""));
        assert_eq!(parse_command("/stop all"), Command::Stop("all"));
        assert_eq!(parse_command("/spawn fix it"), Command::Spawn("fix it"));
        assert_eq!(parse_command("/new"), Command::New);
        assert_eq!(plain_command(" Stop! "), Some("/stop"));
        assert_eq!(plain_command("start   over."), Some("/new"));
        assert_eq!(plain_command("STATUS?"), Some("/status"));
        assert_eq!(plain_command("stop doing that and fix the test"), None);
        assert_eq!(plain_command("/stop"), None);
        assert_eq!(parse_command("/start"), Command::Help);
        assert_eq!(parse_command("/ask what is x"), Command::Ask("what is x"));
        assert_eq!(parse_command("/frob x"), Command::Unknown("frob"));
    }

    fn message(from: i64, chat: i64, kind: &str, is_bot: bool) -> telegram::Message {
        msg_with(from, chat, kind, is_bot, "x", None)
    }

    fn msg_with(
        from: i64,
        chat: i64,
        kind: &str,
        is_bot: bool,
        text: &str,
        reply_to: Option<i64>,
    ) -> telegram::Message {
        let mut v = serde_json::json!({
            "message_id": 1,
            "from": { "id": from, "is_bot": is_bot },
            "chat": { "id": chat, "type": kind },
            "text": text
        });
        if let Some(r) = reply_to {
            v["reply_to_message"] = serde_json::json!({ "message_id": 0, "from": { "id": r, "is_bot": true }, "chat": { "id": chat, "type": kind } });
        }
        serde_json::from_value(v).unwrap()
    }

    fn tg_cfg(groups: &[i64]) -> crate::config::TelegramConfig {
        crate::config::TelegramConfig {
            token: crate::config::Secret::new("1:a"),
            allowed_user_id: 42,
            allowed_chat_ids: groups.to_vec(),
            guests: Vec::new(),
            api_base: String::new(),
            poll_timeout_secs: 30,
            owner_name: "the owner".into(),
        }
    }

    const BOT: i64 = 777;

    fn bot() -> BotIdentity {
        BotIdentity {
            id: BOT,
            username: "example_bot".into(),
        }
    }

    fn accepted(m: &telegram::Message, groups: &[i64]) -> Intake {
        intake(m, &tg_cfg(groups), Some(&bot()))
    }

    #[test]
    fn only_the_configured_user_in_private_chat() {
        let a = |m: &telegram::Message| matches!(accepted(m, &[]), Intake::Accept(_));
        assert!(a(&message(42, 42, "private", false)));
        assert!(!a(&message(43, 43, "private", false)), "other user");
        assert!(!a(&message(42, 42, "private", true)), "bot");
        let mut no_from = message(42, 42, "private", false);
        no_from.from = None;
        assert!(!a(&no_from), "channel post without sender");
        let mut no_text = message(42, 42, "private", false);
        no_text.text = None;
        assert_eq!(accepted(&no_text, &[]), Intake::NotText);
    }

    #[test]
    fn groups_must_be_configured() {
        assert_eq!(
            accepted(&msg_with(42, -100, "group", false, "/status", None), &[]),
            Intake::UnknownGroup
        );
        assert_eq!(
            accepted(&msg_with(43, -100, "group", false, "/status", None), &[]),
            Intake::Ignore,
            "only the owner is told about"
        );
        assert_eq!(
            accepted(&msg_with(42, -200, "supergroup", false, "/status", None), &[-100]),
            Intake::UnknownGroup
        );
    }

    #[test]
    fn in_a_configured_group_only_messages_for_the_bot_from_the_owner() {
        let g = &[-100];
        let take = |text: &str, reply: Option<i64>| accepted(&msg_with(42, -100, "supergroup", false, text, reply), g);
        assert_eq!(take("/status", None), Intake::Accept("/status".into()));
        assert_eq!(
            take("/status@Example_Bot", None),
            Intake::Accept("/status@Example_Bot".into())
        );
        assert_eq!(
            take("/status@other_bot", None),
            Intake::Ignore,
            "command for another bot"
        );
        assert_eq!(
            take("@example_bot what does main.rs do?", None),
            Intake::Accept("what does main.rs do?".into())
        );
        assert_eq!(
            take("hey @EXAMPLE_BOT, list files", None),
            Intake::Accept("hey , list files".into())
        );
        assert_eq!(
            take("follow-up question", Some(BOT)),
            Intake::Accept("follow-up question".into())
        );
        assert_eq!(take("reply to someone else", Some(5)), Intake::Ignore);
        assert_eq!(take("just chatting", None), Intake::Ignore, "ordinary group chatter");
        // Other members can't prompt it, even with a mention or a command.
        let other = |text: &str| accepted(&msg_with(43, -100, "supergroup", false, text, Some(BOT)), g);
        assert_eq!(other("@example_bot do it"), Intake::Ignore);
        assert_eq!(other("/ask do it"), Intake::Ignore);
        assert_eq!(
            accepted(&msg_with(42, -100, "channel", false, "/status", None), g),
            Intake::Ignore
        );
    }

    #[test]
    fn reply_formatting() {
        let r = |o: &str, t: &str, e: Option<&str>| TurnResult {
            outcome: o.into(),
            text: t.into(),
            error: e.map(Into::into),
        };
        assert_eq!(format_reply(&r("succeeded", "hi", None)), "hi");
        assert!(format_reply(&r("interrupted", "", None)).starts_with("Stopped."));
        assert!(format_reply(&r("interrupted", "half", None)).ends_with("half"));
        assert!(format_reply(&r("failed", "", Some("boom"))).contains("boom"));
    }
}
