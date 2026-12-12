//! Plain chat with a local Ollama model (`[ollama]` in the config).
//!
//! The rule is one line: with the chat model on, a plain message (no command) is a chat with it, and everything
//! that works with Claude Code is explicit: `/ask <prompt>` (or `/code`), any other command, a reply to one of a
//! session's answers, or a photo or file. The chat model has no tools and sees no files, sessions or projects:
//! each request holds the system prompt, this person's recent messages in this chat and the new one. Nothing is
//! ever sent to Claude Code in its place: if Ollama is down, the person is told so and nothing else happens.
//!
//! Chat is deliberately not part of the queue: it is not coding work, it persists nothing (the history lives in
//! memory and is forgotten on a restart or `/new`), and it runs off the poll loop so a slow model never holds
//! up other messages.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tracing::{info, warn};

use super::{Bridge, Who, chat_tools};
use crate::chat_model::ChatModel;
use crate::config::OllamaConfig;
use crate::ollama::{self, ChatMessage, Host, Reply};

/// Ends every chat answer, so it is never mistaken for Claude Code's work.
fn label(host: Host) -> &'static str {
    match host {
        Host::Ollama => "_💬 local chat model · can't see your code · /ask to work on it_",
        Host::ClaudeCode => "_💬 chat model via Claude Code · can't see your code · /ask to work on it_",
    }
}

/// How many messages from one person in one chat may wait for the model before further ones are turned away.
const MAX_WAITING: usize = 3;

pub(super) struct Chat {
    client: ChatModel,
    cfg: OllamaConfig,
    /// A sample of the system prompt, used only to size the history budget (the date is filled in per request).
    system: String,
    /// Per (person, chat): the recent conversation. Held while the model answers, so one person's messages in
    /// one chat are answered in order.
    states: std::sync::Mutex<HashMap<(i64, i64), Arc<State>>>,
}

#[derive(Default)]
struct State {
    history: tokio::sync::Mutex<Vec<ChatMessage>>,
    waiting: AtomicUsize,
}

/// Counts a waiting message, and uncounts it however the task ends.
struct Waiting<'a>(&'a AtomicUsize);
impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Chat {
    pub(super) fn new(cfg: &OllamaConfig, owner_name: &str, oc: &crate::opencode::Client) -> anyhow::Result<Self> {
        // Sized for the longer of the two prompts, since the budget only needs to be safe.
        let client = ChatModel::new(cfg, oc)?;
        let host = client.host();
        let system = if cfg.tools {
            ollama::assistant_prompt(
                host,
                client.model(),
                "0000-00-00",
                owner_name,
                cfg.system_prompt.as_deref(),
            )
        } else {
            ollama::system_prompt(host, client.model(), "0000-00-00", cfg.system_prompt.as_deref())
        };
        Ok(Self {
            client,
            cfg: cfg.clone(),
            system,
            states: Default::default(),
        })
    }

    /// Characters of conversation that fit besides the system prompt and the reply (about two characters per
    /// token, on the safe side).
    fn budget(&self) -> usize {
        let tokens = self.cfg.context_tokens.saturating_sub(self.cfg.max_reply_tokens) as usize;
        (tokens * 2).saturating_sub(self.system.chars().count()).max(2000)
    }

    pub(super) fn tools_enabled(&self) -> bool {
        self.cfg.tools
    }

    fn state(&self, who: i64, chat: i64) -> Arc<State> {
        Arc::clone(self.states.lock().unwrap().entry((who, chat)).or_default())
    }
}

/// What to tell the person when the model can't answer. Never includes a URL or a credential.
fn failure_text(e: &ollama::Error, model: &str, host: Host) -> String {
    let how = "Your message wasn't sent anywhere else. For coding, planning or building, start it with /ask.";
    match (e, host) {
        (ollama::Error::Unreachable(_), Host::Ollama) => {
            format!("The local chat model isn't answering right now (is Ollama running?). {how}")
        }
        (ollama::Error::Unreachable(_), Host::ClaudeCode) => {
            format!("The chat model isn't answering right now (is Claude Code running?). {how}")
        }
        (ollama::Error::ModelMissing(_), Host::Ollama) => {
            format!("Ollama doesn't have the chat model {model:?}. Ask whoever runs the bot to `ollama pull` it. {how}")
        }
        (ollama::Error::ModelMissing(_), Host::ClaudeCode) => format!(
            "Claude Code can't use the chat model {model:?}. Ask whoever runs the bot to check `chat.model` (it must be `claude-agent/<model>`, like `claude-agent/haiku`) and that Claude Code is logged in. {how}"
        ),
        (_, Host::Ollama) => format!("The local chat model failed to answer. {how}"),
        (_, Host::ClaudeCode) => format!("The chat model failed to answer. {how}"),
    }
}

impl Bridge {
    /// Whether this person's plain messages go to the chat model.
    pub(super) fn chat_applies(&self, who: &Who) -> bool {
        match &self.chat {
            Some(c) => who.is_owner() || c.cfg.for_admins,
            None => false,
        }
    }

    /// What the chat model is, for `/help`'s routing table.
    pub(super) fn describe_chat(&self) -> Option<String> {
        let c = self.chat.as_ref()?;
        Some(match c.client.host() {
            Host::Ollama => format!("a small local model ({})", c.cfg.model),
            Host::ClaudeCode => format!("{} through Claude Code", c.cfg.model),
        })
    }

    /// Forget this person's chat history, in every chat (`/new`).
    pub(super) fn chat_forget(&self, who: &Who) {
        if let Some(c) = &self.chat {
            let states: Vec<_> = {
                let map = c.states.lock().unwrap();
                map.iter()
                    .filter(|((w, _), _)| *w == who.id)
                    .map(|(_, s)| Arc::clone(s))
                    .collect()
            };
            for s in states {
                // The clear waits for a model still answering, so that answer is forgotten too.
                tokio::spawn(async move { s.history.lock().await.clear() });
            }
        }
    }

    /// Answer a plain message with the chat model, off the poll loop.
    pub(super) fn start_chat(
        self: &Arc<Self>,
        who: &Who,
        chat: i64,
        reply_to: Option<i64>,
        update_id: i64,
        text: &str,
    ) {
        let this = Arc::clone(self);
        let who = who.clone();
        let text = text.to_string();
        tokio::spawn(async move { this.chat_turn(&who, chat, reply_to, update_id, &text).await });
    }

    async fn chat_turn(&self, who: &Who, chat: i64, reply_to: Option<i64>, update_id: i64, text: &str) {
        let Some(c) = &self.chat else { return };
        if text.chars().count() > c.budget() / 2 {
            self.reply_only(
                chat,
                reply_to,
                "That's too long for the small chat model. Send it with /ask to work on it with Claude Code.",
            )
            .await;
            return;
        }
        let state = c.state(who.id, chat);
        if state.waiting.fetch_add(1, Ordering::SeqCst) >= MAX_WAITING {
            state.waiting.fetch_sub(1, Ordering::SeqCst);
            self.reply_only(
                chat,
                reply_to,
                "Still answering your earlier messages; give me a moment.",
            )
            .await;
            return;
        }
        let _waiting = Waiting(&state.waiting);
        let mut history = state.history.lock().await;

        let typing = {
            let tg = self.tg.clone();
            tokio::spawn(async move {
                loop {
                    tg.send_typing(chat).await;
                    tokio::time::sleep(Duration::from_secs(4)).await;
                }
            })
        };
        // The tools are the owner's: all of them in their private chat, only `dispatch` in an allowed group, none
        // for an admin or anyone else (`tool_scope`).
        let scope = self.tool_scope(who, chat);
        let date = &crate::schedule::format_utc(crate::store::now_ms())[..10];
        let (host, model) = (c.client.host(), c.client.model());
        let extra = c.cfg.system_prompt.as_deref();
        let owner = &self.cfg.telegram.owner_name;
        let system = match scope {
            Some(chat_tools::Scope::Private) => ollama::assistant_prompt(host, model, date, owner, extra),
            Some(chat_tools::Scope::Group) => ollama::group_prompt(host, model, date, owner, extra),
            None => ollama::system_prompt(host, model, date, extra),
        };
        let mut messages = vec![ChatMessage::system(system)];
        messages.extend(history.iter().cloned());
        // For the owner's assistant, a message that names a project (or asks what has been happening) comes with that
        // project's recent activity, fetched by the bridge. Only the plain text goes into the history.
        let context = if scope == Some(chat_tools::Scope::Private) {
            self.activity_context(who, text).await
        } else {
            None
        };
        let with_github = context.is_some();
        messages.push(match context {
            Some(context) => ChatMessage::user_with_context(text, context, &self.cfg.telegram.owner_name),
            None => ChatMessage::user(text),
        });
        let specs = scope.map(chat_tools::specs).unwrap_or_default();
        let mut exchange = chat_tools::Exchange {
            update_id,
            text: text.to_string(),
            github: with_github,
            ..Default::default()
        };
        let result = self
            .chat_rounds(c, &mut messages, &specs, who, chat, reply_to, &mut exchange)
            .await;
        typing.abort();

        match result {
            // The bridge handed the message to Claude Code and told the owner itself: nothing more to say, and the chat
            // remembers what happened so a follow-up makes sense.
            Ok(None) => {
                history.push(ChatMessage::user(text));
                history.push(ChatMessage::assistant(
                    "(I sent that to Claude Code as a read-only plan session.)",
                ));
                ollama::trim_history(&mut history, c.cfg.history_turns, c.budget());
            }
            Ok(Some(answer)) => {
                history.push(ChatMessage::user(text));
                history.push(ChatMessage::assistant(answer.clone()));
                ollama::trim_history(&mut history, c.cfg.history_turns, c.budget());
                drop(history);
                // The label is added by the bridge, after the model's text, so a chat answer is never mistaken for
                // Claude Code's (or for a "Queued" acknowledgement). It is not part of the history.
                let answer = format!("{answer}\n\n{}", label(c.client.host()));
                // The owner gets a button under the answer that sends their own message, word for word, to a new
                // read-only plan session (see `send_to_opencode_tap`): the way from "that's a coding question" to
                // Claude Code without retyping it, and without the model deciding anything.
                // Not when the model already proposed a confirm card for this message: two ways to act on one answer is
                // one too many.
                if !exchange.proposed && self.send_button_applies(who, chat, text) {
                    self.send_with_send_button(who, chat, reply_to, &answer, text).await;
                } else {
                    self.reply_markdown(chat, reply_to, &answer).await;
                }
            }
            Err(e) => {
                // The error text holds no URL and no message content; log it for the person running the bot.
                warn!(user = who.id, "the local chat model failed: {e}");
                drop(history);
                self.reply_only(chat, reply_to, &failure_text(&e, c.client.model(), c.client.host()))
                    .await;
            }
        }
    }

    /// Ask the model, answering its tool calls (when `specs` has any) until it gives text. Only the final text goes
    /// into the history; tool results are untrusted text that stays in this one exchange.
    #[allow(clippy::too_many_arguments)]
    async fn chat_rounds(
        &self,
        c: &Chat,
        messages: &mut Vec<ChatMessage>,
        specs: &[serde_json::Value],
        who: &Who,
        chat: i64,
        reply_to: Option<i64>,
        ex: &mut chat_tools::Exchange,
    ) -> Result<Option<String>, ollama::Error> {
        for round in 0..chat_tools::MAX_ROUNDS {
            // The last round offers no tools, so the model has to answer in words.
            let offer = if round + 1 < chat_tools::MAX_ROUNDS { specs } else { &[] };
            match c.client.chat(messages, offer).await? {
                Reply::Text(t) => return Ok(Some(t)),
                Reply::Calls(calls) => {
                    messages.push(ChatMessage::assistant_calls(calls.clone()));
                    for call in &calls {
                        let out = self.run_tool(who, chat, reply_to, call, ex).await;
                        messages.push(ChatMessage::tool(&call.name, out));
                    }
                    if ex.dispatched {
                        return Ok(None);
                    }
                }
            }
        }
        Err(ollama::Error::Decode("too many tool rounds".into()))
    }

    /// Log whether the chat model is reachable at startup. Never fails startup: Ollama can come up later.
    pub(super) async fn chat_startup_note(&self) {
        let Some(c) = &self.chat else { return };
        let dir = self.cfg.opencode.project_dir.to_string_lossy().into_owned();
        match c.client.missing(&dir).await {
            Ok(None) => {
                info!(model = %c.cfg.model, "the chat model is available: plain messages chat with it");
            }
            Ok(Some(_)) => warn!(
                model = %c.cfg.model,
                "the chat model isn't available (Ollama: run `ollama pull` for it; Claude Code: it must be `claude-agent/<model>` and logged in); plain messages will say so until then"
            ),
            Err(e) => warn!("the chat model isn't reachable yet ({e}); plain messages will say so until it is"),
        }
    }
}
