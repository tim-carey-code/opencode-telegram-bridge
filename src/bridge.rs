//! The bridge itself: startup checks, the Telegram update handler and the queue worker.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::sync::Notify;
use tracing::{debug, error, info, warn};

use crate::config::{Config, ModelRef};
use crate::opencode::{self, TurnResult};
use crate::store::{self, Prompt, State, Store};
use crate::telegram::{self, Update};

/// The command menu shown in Telegram when you type "/".
pub const COMMANDS: &[(&str, &str)] = &[
    ("ask", "Queue a prompt (handy in groups): /ask <prompt>"),
    ("btw", "Side question from the current context, kept out of history"),
    ("status", "Is a turn running, and how many prompts are waiting"),
    ("queue", "List the running and waiting prompts"),
    ("cancel", "Drop a waiting prompt: /cancel <n>"),
    ("stop", "Interrupt the current turn"),
    ("retry", "Run the last finished prompt again"),
    ("models", "List the available models: /models [filter]"),
    ("model", "Show or switch the model: /model <name>"),
    ("effort", "Show or set reasoning effort: /effort <level>"),
    ("compact", "Summarise the session's history to keep it small"),
    ("project", "Show or switch the project: /project <name>"),
    ("new", "Start a fresh session (only when idle)"),
    ("sessions", "List this project's sessions, or switch: /sessions <n>"),
    ("help", "What this bot can do"),
];

const HELP: &str = "Send any text to queue it as a prompt for OpenCode. In a group, use /ask <prompt>, \
mention the bot, or reply to one of its messages.\n\n\
/ask <prompt> - queue a prompt\n\
/btw <question> - side question from the session's current context; not added to its history\n\
/status - whether a turn is running and how many prompts are waiting\n\
/queue - list the running and waiting prompts\n\
/cancel <n> - drop waiting prompt n from /queue\n\
/stop - interrupt the current turn\n\
/retry - run the last finished prompt again\n\
/models [filter] - list the available models, by provider\n\
/model [name|default] - show or switch the model\n\
/effort [level|default] - show or set reasoning effort\n\
/compact - summarise the session's history\n\
/project [name] - show or switch the project (only when idle)\n\
/new - start a fresh session (only when idle and the queue is empty)\n\
/sessions [n] - list this project's sessions, or switch to session n (only when idle)";

mod commands;

pub struct Bridge {
    cfg: Config,
    store: Store,
    oc: opencode::Client,
    tg: telegram::Client,
    wake: Notify,
    bot: std::sync::OnceLock<BotIdentity>,
}

#[derive(Debug, PartialEq, Eq)]
enum Command<'a> {
    Prompt(&'a str),
    Ask(&'a str),
    Btw(&'a str),
    Status,
    Stop,
    New,
    Queue,
    Cancel(&'a str),
    Retry,
    Model(&'a str),
    Models(&'a str),
    Sessions(&'a str),
    Effort(&'a str),
    Compact,
    Project(&'a str),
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
        "stop" => Command::Stop,
        "new" => Command::New,
        "queue" => Command::Queue,
        "cancel" => Command::Cancel(args),
        "retry" => Command::Retry,
        "model" => Command::Model(args),
        "models" => Command::Models(args),
        "sessions" | "session" => Command::Sessions(args),
        "effort" => Command::Effort(args),
        "compact" => Command::Compact,
        "project" => Command::Project(args),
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
    Ignore,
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
    if from.is_bot || from.id != cfg.allowed_user_id {
        return Intake::Ignore;
    }
    match msg.chat.kind.as_str() {
        "private" if msg.chat.id == cfg.allowed_user_id => match &msg.text {
            Some(t) => Intake::Accept(t.clone()),
            None => Intake::NotText,
        },
        "group" | "supergroup" => {
            if !cfg.allowed_chat_ids.contains(&msg.chat.id) {
                return Intake::UnknownGroup;
            }
            let Some(text) = msg.text.as_deref().map(str::trim) else {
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

fn new_session_id() -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("ses_telegram_{ms}")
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
        let oc = opencode::Client::new(&cfg.opencode)?;
        let tg = telegram::Client::new(&cfg.telegram)?;
        Ok(Arc::new(Self {
            cfg,
            store,
            oc,
            tg,
            wake: Notify::new(),
            bot: std::sync::OnceLock::new(),
        }))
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

        // A directory OpenCode has not loaded yet can answer with an empty agent list
        // while it starts up; give it a few seconds before calling the agent missing.
        let mut agents = Vec::new();
        for attempt in 0..10 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            agents = self.list_agents_checked(&self.current_dir()?).await?;
            if !agents.is_empty() {
                break;
            }
        }
        if !agents.iter().any(|a| a.id == self.cfg.opencode.agent) {
            let names: Vec<_> = agents.iter().map(|a| a.id.as_str()).collect();
            bail!(
                "OpenCode has no agent {:?}; available: {}",
                self.cfg.opencode.agent,
                names.join(", ")
            );
        }
        let dir = self.current_dir()?;
        info!(url = %self.cfg.opencode.url, dir = %dir, "OpenCode connection OK");

        let session = self.ensure_session().await?;
        self.apply_model(&session, &dir).await?;
        Ok(())
    }

    async fn list_agents_checked(&self, dir: &str) -> Result<Vec<opencode::AgentInfo>> {
        self.oc.list_agents(dir).await.map_err(|e| {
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

    /// The model the session should use: a `/model` override, else the configured model,
    /// with a `/effort` override as its variant.
    fn wanted_model(&self) -> Result<Option<ModelRef>> {
        let mut want = match self.store.get(store::KEY_MODEL)? {
            Some(label) => parse_model_label(&label),
            None => None,
        }
        .or_else(|| self.cfg.opencode.model.clone());
        if let (Some(m), Some(effort)) = (want.as_mut(), self.store.get(store::KEY_EFFORT)?) {
            m.variant = Some(effort);
        }
        Ok(want)
    }

    /// Pin the wanted model on the session (also on a session created before it was chosen),
    /// or log which default model OpenCode will use.
    async fn apply_model(&self, session: &str, dir: &str) -> Result<()> {
        let Some(want) = self.wanted_model()? else {
            if let Some(effort) = self.store.get(store::KEY_EFFORT)? {
                // Effort without a chosen model: keep the session's own model, change its variant.
                if let Some(mut m) = self.session_model(session, dir).await? {
                    m.variant = Some(effort);
                    self.oc
                        .set_model(session, &m)
                        .await
                        .context("cannot set the session model")?;
                }
                return Ok(());
            }
            match self.oc.default_model(dir).await {
                Ok(Some(m)) => info!(model = %m.label(), "no model configured; OpenCode's default applies"),
                Ok(None) => warn!("no model configured and OpenCode reports no default model"),
                Err(e) => warn!("cannot read OpenCode's default model: {e}"),
            }
            return Ok(());
        };
        let models = self.oc.list_models(dir).await.context("cannot list OpenCode models")?;
        if !models.iter().any(|m| m.matches(&want)) {
            if self.store.get(store::KEY_MODEL)?.is_some() {
                warn!(model = %format!("{}/{}", want.provider_id, want.id), "the /model choice is no longer available; using the configured model");
                self.store.delete(store::KEY_MODEL)?;
                self.store.delete(store::KEY_EFFORT)?;
                return Box::pin(self.apply_model(session, dir)).await;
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
        self.oc
            .set_model(session, &want)
            .await
            .context("cannot set the session model")?;
        info!(model = %format!("{}/{}", want.provider_id, want.id), effort = want.variant.as_deref().unwrap_or("default"), "session model set");
        Ok(())
    }

    /// The model the session uses now, falling back to OpenCode's default.
    async fn session_model(&self, session: &str, dir: &str) -> Result<Option<ModelRef>> {
        if let Some(m) = self.oc.get_session(session).await?.model {
            return Ok(Some(ModelRef {
                provider_id: m.provider_id,
                id: m.id,
                variant: m.variant.filter(|v| v != "default"),
            }));
        }
        Ok(self.oc.default_model(dir).await?.map(|m| ModelRef {
            provider_id: m.provider_id.clone(),
            id: m.ref_id().to_string(),
            variant: None,
        }))
    }

    /// The project directory the current session belongs to.
    fn current_dir(&self) -> Result<String> {
        let projects = &self.cfg.opencode.projects;
        if let Some(dir) = self.store.get(store::KEY_PROJECT)?
            && projects.iter().any(|(_, d)| d.to_string_lossy() == dir)
        {
            return Ok(dir);
        }
        Ok(self.cfg.opencode.project_dir.to_string_lossy().into_owned())
    }

    async fn create_session(&self, dir: &str) -> Result<String> {
        let id = new_session_id();
        let o = &self.cfg.opencode;
        let model = self.wanted_model()?;
        let info = self
            .oc
            .create_session(dir, &id, &o.agent, model.as_ref(), &o.permissions)
            .await
            .context("cannot create OpenCode session")?;
        info!(session = %info.id, "created OpenCode session");
        Ok(info.id)
    }

    async fn ensure_session(&self) -> Result<String> {
        let dir = self.current_dir()?;
        if self.store.get(store::KEY_PROJECT)?.as_deref() != Some(dir.as_str()) {
            // First start, or the project list changed: the stored session may belong elsewhere.
            if self.store.get(store::KEY_PROJECT)?.is_some() {
                self.store.delete(store::KEY_SESSION)?;
            }
            self.store.set(store::KEY_PROJECT, &dir)?;
        }
        if let Some(id) = self.store.get(store::KEY_SESSION)? {
            match self.oc.get_session(&id).await {
                Ok(_) => {
                    info!(session = %id, "using persisted OpenCode session");
                    return Ok(id);
                }
                Err(e) if e.is_not_found() => {
                    warn!(session = %id, "persisted session no longer exists; creating a new one")
                }
                Err(e) => return Err(e).context("cannot read the persisted OpenCode session"),
            }
        }
        let id = self.create_session(&dir).await?;
        self.store.set(store::KEY_SESSION, &id)?;
        self.store.set(&store::session_key(&dir), &id)?;
        Ok(id)
    }

    fn current_session(&self) -> Result<String> {
        self.store
            .get(store::KEY_SESSION)?
            .context("no session (startup checks did not run)")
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
                if let Err(e) = self.handle_update(update).await {
                    // The update stays unacknowledged, so Telegram delivers it again.
                    error!(update_id = id, "handling update failed: {e:#}");
                    backoff(&mut attempt).await;
                    break;
                }
                offset = id + 1;
                self.store.set(store::KEY_OFFSET, &offset.to_string())?;
            }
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
        let Some(msg) = update.message else { return Ok(()) };
        let text = match intake(&msg, &self.cfg.telegram, self.bot.get()) {
            Intake::Accept(t) => t,
            Intake::NotText => {
                self.reply(msg.chat.id, Some(msg.message_id), "Only text messages are supported.")
                    .await;
                return Ok(());
            }
            Intake::UnknownGroup => {
                // The chat ID isn't secret; logging it is how the owner finds it for the config.
                info!(
                    chat_id = msg.chat.id,
                    "ignored your message in a group that is not configured; add this chat_id to telegram.allowed_chat_ids to use the bot there"
                );
                return Ok(());
            }
            Intake::Ignore => {
                debug!(chat_type = %msg.chat.kind, "ignored a message not meant for the bridge");
                return Ok(());
            }
        };
        let text = text.as_str();
        let chat = msg.chat.id;
        let mid = Some(msg.message_id);
        match parse_command(text) {
            Command::Prompt("") => {}
            Command::Ask("") => self.reply(chat, mid, "Usage: /ask <prompt>").await,
            Command::Prompt(prompt) | Command::Ask(prompt) => {
                // Persist first, then acknowledge.
                let q = self.store.enqueue(update.update_id, chat, msg.message_id, prompt)?;
                if !q.duplicate || matches!(q.prompt.state, State::Queued | State::Active) {
                    let ack = match q.ahead {
                        0 => "Queued. Nothing ahead of it.".to_string(),
                        1 => "Queued. 1 prompt ahead of it.".to_string(),
                        n => format!("Queued. {n} prompts ahead of it."),
                    };
                    self.reply(chat, mid, &ack).await;
                }
                self.wake.notify_one();
            }
            Command::Status => {
                let text = self.status_text().await?;
                self.reply(chat, mid, &text).await;
            }
            Command::Stop => {
                let text = self.stop().await?;
                self.reply(chat, mid, &text).await;
            }
            Command::New => {
                let text = self.new_session().await?;
                self.reply(chat, mid, &text).await;
            }
            Command::Btw("") => self.reply(chat, mid, "Usage: /btw <question>").await,
            Command::Btw(question) => {
                // Off the main queue and off the update loop.
                let this = Arc::clone(self);
                let question = question.to_string();
                tokio::spawn(async move {
                    let text = this.btw(&question, chat).await;
                    this.reply_markdown(chat, mid, &text).await;
                });
            }
            Command::Queue => {
                let text = self.queue_text()?;
                self.reply(chat, mid, &text).await;
            }
            Command::Cancel(arg) => {
                let text = self.cancel(arg)?;
                self.reply(chat, mid, &text).await;
            }
            Command::Retry => {
                let text = self.retry(update.update_id, chat, msg.message_id)?;
                self.reply(chat, mid, &text).await;
            }
            Command::Model(arg) => {
                let text = self.model_cmd(arg).await;
                self.reply(chat, mid, &text).await;
            }
            Command::Sessions(arg) => {
                let text = self.sessions_cmd(arg).await;
                self.reply(chat, mid, &text).await;
            }
            Command::Models(arg) => {
                let text = self.models_cmd(arg).await;
                self.reply(chat, mid, &text).await;
            }
            Command::Effort(arg) => {
                let text = self.effort_cmd(arg).await;
                self.reply(chat, mid, &text).await;
            }
            Command::Compact => {
                let text = self.compact(update.update_id).await;
                self.reply(chat, mid, &text).await;
            }
            Command::Project(arg) => {
                let text = self.project_cmd(arg).await;
                self.reply(chat, mid, &text).await;
            }
            Command::Help => self.reply(chat, mid, HELP).await,
            Command::Unknown(name) => {
                self.reply(chat, mid, &format!("Unknown command /{name}.\n\n{HELP}"))
                    .await
            }
        }
        Ok(())
    }

    /// Send model output, rendering its Markdown.
    async fn reply_markdown(&self, chat: i64, reply_to: Option<i64>, text: &str) {
        if let Err(e) = self.tg.send_markdown(chat, text, reply_to).await {
            error!("sending a Telegram message failed: {e}");
        }
    }

    async fn reply(&self, chat: i64, reply_to: Option<i64>, text: &str) {
        if let Err(e) = self.tg.send_text(chat, text, reply_to).await {
            error!("sending a Telegram message failed: {e}");
        }
    }

    async fn status_text(&self) -> Result<String> {
        let counts = self.store.counts()?;
        let session = self.current_session()?;
        let running = match self.oc.is_running(&session).await {
            Ok(r) => Some(r),
            Err(e) => {
                warn!("cannot read OpenCode activity: {e}");
                None
            }
        };
        let turn = match (counts.active, running) {
            (_, Some(true)) => "A turn is running.",
            (true, Some(false)) => "A prompt is being handed to OpenCode.",
            (true, None) => "A prompt is active (OpenCode is unreachable right now).",
            (false, _) => "No turn is running.",
        };
        let waiting = match counts.waiting {
            0 => "No prompts waiting.".to_string(),
            1 => "1 prompt waiting.".to_string(),
            n => format!("{n} prompts waiting."),
        };
        Ok(format!("{turn} {waiting}"))
    }

    async fn stop(&self) -> Result<String> {
        let Some(active) = self.store.active()? else {
            return Ok("Nothing is running.".into());
        };
        let session = active.session_id.clone().unwrap_or(self.current_session()?);
        match self.oc.interrupt(&session).await {
            Ok(true) => {
                Ok("Stopping the current turn. The next prompt starts once OpenCode confirms it has ended.".into())
            }
            Ok(false) => Ok("OpenCode had no running turn to stop.".into()),
            Err(e) => Ok(format!("Could not stop the turn: {e}")),
        }
    }

    async fn new_session(&self) -> Result<String> {
        let counts = self.store.counts()?;
        if counts.active || counts.waiting > 0 {
            return Ok(format!(
                "Not starting a new session while busy ({}{} waiting). Use /stop and wait for the queue to drain.",
                if counts.active { "a turn is running, " } else { "" },
                counts.waiting
            ));
        }
        let session = self.current_session()?;
        if self.oc.is_running(&session).await.unwrap_or(false) {
            return Ok("OpenCode is still running a turn in this session. Try again once it ends.".into());
        }
        let dir = self.current_dir()?;
        let id = self.create_session(&dir).await?;
        if self
            .store
            .set_if_idle(&[(store::KEY_SESSION, &id), (&store::session_key(&dir), &id)])?
        {
            Ok("Started a fresh session.".into())
        } else {
            Ok("A prompt arrived meanwhile, so the current session was kept.".into())
        }
    }

    async fn btw(&self, question: &str, chat: i64) -> String {
        let session = match self.current_session() {
            Ok(s) => s,
            Err(e) => return format!("/btw failed: {e}"),
        };
        let running = match self.oc.is_running(&session).await {
            Ok(r) => r,
            Err(e) => return format!("/btw failed: {e}"),
        };
        if running && !self.cfg.opencode.btw_during_turn {
            return "/btw is temporarily unavailable while a turn is running.".into();
        }
        self.tg.send_typing(chat).await;
        match self.oc.generate(&session, question).await {
            Ok(text) if text.trim().is_empty() => "btw: (no answer)".into(),
            Ok(text) => format!("btw: {text}"),
            Err(e) if running => {
                warn!("/btw during a running turn failed: {e}");
                "/btw is temporarily unavailable while a turn is running.".into()
            }
            Err(e) => format!("/btw failed: {e}"),
        }
    }

    /// Process the queue forever, one prompt at a time, in arrival order.
    pub async fn work(self: &Arc<Self>) -> Result<()> {
        loop {
            match self.store.next()? {
                Some(p) => self.process(p).await?,
                None => {
                    let _ = tokio::time::timeout(Duration::from_secs(30), self.wake.notified()).await;
                }
            }
        }
    }

    async fn process(&self, mut p: Prompt) -> Result<()> {
        let session = match &p.session_id {
            Some(s) => s.clone(),
            None => self.current_session()?,
        };
        if p.state == State::Queued {
            self.store.mark_active(p.id, &session)?;
            p.state = State::Active;
        }
        info!(prompt = p.id, resumed = p.submitted, "processing prompt");

        if let Err(e) = self.submit(&p, &session).await {
            let text = format!("Could not hand the prompt to OpenCode: {e}");
            self.store.finish(p.id, State::Failed, Some(&e.to_string()))?;
            self.reply(p.chat_id, Some(p.tg_message_id), &text).await;
            return Ok(());
        }

        self.tg.send_typing(p.chat_id).await;
        let result = self.wait_for_turn(&p, &session).await;
        let text = format_reply(&result);
        self.reply_markdown(p.chat_id, Some(p.tg_message_id), &text).await;
        let state = if result.outcome == "failed" {
            State::Failed
        } else {
            State::Done
        };
        self.store.finish(p.id, state, result.error.as_deref())?;
        info!(prompt = p.id, outcome = %result.outcome, "prompt finished");
        Ok(())
    }

    /// Submit once. After a restart, check OpenCode first; the message ID makes a resubmission a no-op anyway.
    async fn submit(&self, p: &Prompt, session: &str) -> Result<(), opencode::Error> {
        let mut attempt = 0;
        loop {
            let res = async {
                if p.submitted && self.oc.get_message(session, &p.oc_message_id).await?.is_some() {
                    return Ok(());
                }
                self.oc.prompt(session, &p.oc_message_id, &p.text).await
            }
            .await;
            match res {
                Ok(()) => {
                    if !p.submitted
                        && let Err(e) = self.store.mark_submitted(p.id)
                    {
                        error!("cannot record submission: {e:#}");
                    }
                    return Ok(());
                }
                Err(e) if e.is_transient() => {
                    warn!("submitting prompt {} failed, retrying: {e}", p.id);
                    backoff(&mut attempt).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    async fn wait_for_turn(&self, p: &Prompt, session: &str) -> TurnResult {
        let mut attempt = 0;
        let mut idle_polls = 0u32;
        loop {
            let step: Result<Option<TurnResult>, opencode::Error> = async {
                if let Some(after) = self.oc.messages_after(session, &p.oc_message_id).await?
                    && let Some(r) = opencode::turn_result(&after)
                {
                    return Ok(Some(r));
                }
                if self.oc.is_running(session).await? {
                    idle_polls = 0;
                    // Long wait; a timeout just means "still running".
                    match self.oc.wait_idle(session, Duration::from_secs(300)).await {
                        Ok(()) => {}
                        Err(opencode::Error::Transport(_)) => {}
                        Err(e) => return Err(e),
                    }
                } else {
                    idle_polls += 1;
                    // Idle but no result: the prompt may still sit in the inbox (for example after an
                    // OpenCode restart). Re-sending it with the same ID is a no-op that also wakes the agent.
                    if idle_polls.is_multiple_of(30) {
                        self.oc.prompt(session, &p.oc_message_id, &p.text).await?;
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                Ok(None)
            }
            .await;
            match step {
                Ok(Some(r)) => return r,
                Ok(None) => attempt = 0,
                Err(e) if e.is_not_found() => {
                    return TurnResult {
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
        }
    }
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
        assert_eq!(parse_command("/STOP"), Command::Stop);
        assert_eq!(parse_command("/new"), Command::New);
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
            api_base: String::new(),
            poll_timeout_secs: 30,
        }
    }

    const BOT: i64 = 777;

    fn bot() -> BotIdentity {
        BotIdentity {
            id: BOT,
            username: "wrench_dude_bot".into(),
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
            take("/status@Wrench_Dude_Bot", None),
            Intake::Accept("/status@Wrench_Dude_Bot".into())
        );
        assert_eq!(
            take("/status@other_bot", None),
            Intake::Ignore,
            "command for another bot"
        );
        assert_eq!(
            take("@wrench_dude_bot what does main.rs do?", None),
            Intake::Accept("what does main.rs do?".into())
        );
        assert_eq!(
            take("hey @WRENCH_DUDE_BOT, list files", None),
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
        assert_eq!(other("@wrench_dude_bot do it"), Intake::Ignore);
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
