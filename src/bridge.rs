//! The bridge itself: startup checks, the Telegram update handler and the queue worker.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::sync::Notify;
use tracing::{debug, error, info, warn};

use crate::config::Config;
use crate::opencode::{self, TurnResult};
use crate::store::{self, Prompt, State, Store};
use crate::telegram::{self, Update};

/// The command menu shown in Telegram when you type "/".
pub const COMMANDS: &[(&str, &str)] = &[
    ("btw", "Side question from the current context, kept out of history"),
    ("status", "Is a turn running, and how many prompts are waiting"),
    ("stop", "Interrupt the current turn"),
    ("new", "Start a fresh session (only when idle)"),
    ("help", "What this bot can do"),
];

const HELP: &str = "Send any text to queue it as a prompt for OpenCode.\n\n\
/btw <question> - side question from the session's current context; not added to its history\n\
/status - whether a turn is running and how many prompts are waiting\n\
/stop - interrupt the current turn\n\
/new - start a fresh session (only when idle and the queue is empty)";

pub struct Bridge {
    cfg: Config,
    store: Store,
    oc: opencode::Client,
    tg: telegram::Client,
    wake: Notify,
}

#[derive(Debug, PartialEq, Eq)]
enum Command<'a> {
    Prompt(&'a str),
    Btw(&'a str),
    Status,
    Stop,
    New,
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
        "btw" => Command::Btw(args),
        "status" => Command::Status,
        "stop" => Command::Stop,
        "new" => Command::New,
        "help" | "start" => Command::Help,
        _ => Command::Unknown(name),
    }
}

/// Only text from the configured user, in their private chat with the bot, is accepted.
fn authorized(msg: &telegram::Message, allowed_user_id: i64) -> bool {
    let Some(from) = &msg.from else { return false };
    msg.chat.kind == "private" && !from.is_bot && from.id == allowed_user_id && msg.chat.id == allowed_user_id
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
            agents = self.list_agents_checked().await?;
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
        info!(url = %self.cfg.opencode.url, dir = %self.cfg.opencode.project_dir.display(), "OpenCode connection OK");

        let session = self.ensure_session().await?;
        self.apply_model(&session).await?;
        Ok(())
    }

    async fn list_agents_checked(&self) -> Result<Vec<opencode::AgentInfo>> {
        self.oc.list_agents().await.map_err(|e| {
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

    /// Pin the configured model on the session (also on a session created before the model was configured),
    /// or log which default model OpenCode will use.
    async fn apply_model(&self, session: &str) -> Result<()> {
        let Some(want) = &self.cfg.opencode.model else {
            match self.oc.default_model().await {
                Ok(Some(m)) => info!(model = %m.label(), "no model configured; OpenCode's default applies"),
                Ok(None) => warn!("no model configured and OpenCode reports no default model"),
                Err(e) => warn!("cannot read OpenCode's default model: {e}"),
            }
            return Ok(());
        };
        let models = self.oc.list_models().await.context("cannot list OpenCode models")?;
        if !models.iter().any(|m| m.matches(want)) {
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
            .set_model(session, want)
            .await
            .context("cannot set the session model")?;
        info!(model = %format!("{}/{}", want.provider_id, want.id), "session model set");
        Ok(())
    }

    async fn create_session(&self) -> Result<String> {
        let id = new_session_id();
        let o = &self.cfg.opencode;
        let info = self
            .oc
            .create_session(&id, "Telegram", &o.agent, o.model.as_ref(), &o.permissions)
            .await
            .context("cannot create OpenCode session")?;
        info!(session = %info.id, "created OpenCode session");
        Ok(info.id)
    }

    async fn ensure_session(&self) -> Result<String> {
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
        let id = self.create_session().await?;
        self.store.set(store::KEY_SESSION, &id)?;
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
        if !authorized(&msg, self.cfg.telegram.allowed_user_id) {
            debug!(chat_type = %msg.chat.kind, "ignored message from an unauthorized user or a non-private chat");
            return Ok(());
        }
        let Some(text) = msg.text.as_deref() else {
            self.reply(msg.chat.id, Some(msg.message_id), "Only text messages are supported.")
                .await;
            return Ok(());
        };
        let chat = msg.chat.id;
        let mid = Some(msg.message_id);
        match parse_command(text) {
            Command::Prompt("") => {}
            Command::Prompt(prompt) => {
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
        let id = self.create_session().await?;
        if self.store.replace_session_if_idle(&id)? {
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
        assert_eq!(parse_command("/frob x"), Command::Unknown("frob"));
    }

    fn message(from: i64, chat: i64, kind: &str, is_bot: bool) -> telegram::Message {
        serde_json::from_value(serde_json::json!({
            "message_id": 1,
            "from": { "id": from, "is_bot": is_bot },
            "chat": { "id": chat, "type": kind },
            "text": "x"
        }))
        .unwrap()
    }

    #[test]
    fn only_the_configured_user_in_private_chat() {
        assert!(authorized(&message(42, 42, "private", false), 42));
        assert!(!authorized(&message(43, 43, "private", false), 42), "other user");
        assert!(!authorized(&message(42, -100, "group", false), 42), "group");
        assert!(!authorized(&message(42, -100, "supergroup", false), 42), "supergroup");
        assert!(!authorized(&message(42, 42, "private", true), 42), "bot");
        let mut no_from = message(42, 42, "private", false);
        no_from.from = None;
        assert!(!authorized(&no_from, 42), "channel post without sender");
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
