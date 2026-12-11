//! Inline-keyboard cards: tap to pick a model (provider first, then a page of its models), an
//! effort level or a session. A card's choices are stored under its message, and each button
//! carries only a short action and an index, since Telegram caps `callback_data` at 64 bytes.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tracing::{error, warn};

use super::commands::{label_of, provider_heading};
use super::{Bridge, Who};
use crate::config::ModelRef;
use crate::opencode::ModelInfo;
use crate::telegram::{Button, CallbackQuery};

/// Model buttons per page.
const PAGE: usize = 8;

/// What a card offers, kept in the kv table under [`card_key`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Card {
    /// Provider IDs.
    Providers { items: Vec<String> },
    /// `provider/model` labels of one provider, shown a page at a time.
    Models { provider: String, items: Vec<String> },
    /// Effort levels, `default` first.
    Effort { items: Vec<String> },
    /// Project names, in config order.
    Projects { items: Vec<String> },
    /// Session IDs, in `/sessions` order.
    Sessions { items: Vec<String> },
    /// Session IDs offered by "Close a session…".
    CloseList { items: Vec<String> },
    /// A yes/no question (`ConfirmAction`): one card, one set of buttons (`c:k:0` yes, `c:k:1` cancel), one tap path.
    Confirm { action: ConfirmAction },
    /// Older versions' "Close this session?"; still answered, through [`Card::confirm_parts`].
    CloseConfirm { session: String },
    /// Toggle buttons for closing several sessions at once; `selected` are indexes into `items`.
    CloseMulti { items: Vec<String>, selected: Vec<usize> },
    /// Older versions' "Close these sessions?" for the chosen session IDs.
    CloseMultiConfirm { items: Vec<String> },
    /// The status card (`/status`, `/queue`, `/dashboard`): buttons switch the view and refresh it.
    Status { view: super::dash::View },
    /// The dashboard as older versions stored it; a tap refreshes it (and turns it into a status card).
    Dashboard,
    /// Plan or build for one session.
    Mode { session: String },
    /// Older versions' "Switch to build?" for one session.
    ModeConfirm { session: String },
    /// Older versions' "Undo the last turn?" for one session; `message_id` is that turn's prompt.
    Undo { session: String, message_id: String },
    /// "Do what the chat assistant proposed?" (`chat_tools`): Confirm runs the stored action, once.
    Tool { action: super::chat_tools::ToolAction },
    /// The "Send to OpenCode" button under a chat answer: the owner's own message, sent by their tap to a new read-only
    /// plan session. `reply_to` is that message's ID (0: none).
    SendToOpenCode {
        text: String,
        reply_to: i64,
        /// In the private chat: the folder of the project the owner was in when they asked. The tap refuses if they
        /// moved to another project since. Empty in a group, where the project is the group's own.
        #[serde(default)]
        dir: String,
    },
    /// "Push and open a PR?" after a build turn.
    OpenPr {
        session: String,
        /// The branch the PR goes to, as the card showed it (empty on cards from older versions).
        #[serde(default)]
        base: String,
        /// The commit the folder was on when the card was made; the tap refuses if it moved.
        #[serde(default)]
        head: String,
        title: String,
        /// The pull request description shown on the card and posted as the PR body.
        #[serde(default)]
        body: String,
        /// New files older than this (ms since the epoch) are leftovers from before the turn and are not included.
        #[serde(default)]
        since_ms: i64,
        /// The files and contents the card showed, as `github::Changes::fingerprint`.
        fingerprint: String,
        /// The listed files, committed exactly as shown.
        files: Vec<crate::github::Entry>,
    },
}

/// What a [`Card::Confirm`] will do when the person taps yes. The tap re-checks everything the action depends on.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "do", rename_all = "snake_case")]
pub(super) enum ConfirmAction {
    /// Archive these sessions (one or several), each re-checked as the person's own.
    Close { sessions: Vec<String> },
    /// Switch one session to build mode.
    Build { session: String },
    /// Undo one session's last turn; `message_id` is that turn's prompt.
    Undo { session: String, message_id: String },
}

impl ConfirmAction {
    /// Whether a yes moves the person's current session or mode, so the tap has to run on the poll loop (see
    /// [`Card::switches_context`]): building changes the mode the next message runs in, and closing the current
    /// session moves them to another one. Closing others and undoing can wait.
    fn switches_context(&self, current: &str) -> bool {
        match self {
            ConfirmAction::Close { sessions } => sessions.iter().any(|s| s == current),
            ConfirmAction::Build { .. } => true,
            ConfirmAction::Undo { .. } => false,
        }
    }
}

/// The two buttons of every confirm card.
pub(super) fn confirm_rows(yes: &str) -> Vec<Vec<Button>> {
    vec![vec![button(yes, "c:k:0".into()), button("Cancel", "c:k:1".into())]]
}

impl Card {
    /// A yes/no card as its action and whether this tap says yes: the current [`Card::Confirm`], or one of the four
    /// older cards (stored by older versions, with their own button numbers) read the same way.
    fn confirm_parts(&self, action: char, n: usize) -> Option<(ConfirmAction, bool)> {
        match (self, action) {
            (Card::Confirm { action: a }, 'k') => Some((a.clone(), n == 0)),
            (Card::CloseConfirm { session }, 'y') => Some((
                ConfirmAction::Close {
                    sessions: vec![session.clone()],
                },
                n == 0,
            )),
            (Card::CloseMultiConfirm { items }, 'y') => Some((
                ConfirmAction::Close {
                    sessions: items.clone(),
                },
                n == 0,
            )),
            (Card::ModeConfirm { session }, 'o') => Some((
                ConfirmAction::Build {
                    session: session.clone(),
                },
                n == 2,
            )),
            (Card::Undo { session, message_id }, 'u') => Some((
                ConfirmAction::Undo {
                    session: session.clone(),
                    message_id: message_id.clone(),
                },
                n == 0,
            )),
            _ => None,
        }
    }
}

/// A card as stored: who asked for it, and what it offers. Only that person may tap it.
#[derive(Debug, Serialize, Deserialize)]
struct Stored {
    user: i64,
    #[serde(flatten)]
    card: Card,
}

/// The label of the button under a chat answer.
const SEND_BUTTON: &str = "▶ Send to OpenCode (plan, read-only)";

fn card_key(chat: i64, message: i64) -> String {
    format!("card:{chat}:{message}")
}

fn stored(who: &Who, card: &Card) -> String {
    serde_json::to_string(&Stored {
        user: who.id,
        card: card.clone(),
    })
    .unwrap_or_default()
}

fn button(text: impl Into<String>, data: String) -> Button {
    let mut text: String = text.into();
    if text.chars().count() > 48 {
        text = text.chars().take(47).collect::<String>() + "…";
    }
    (text, data)
}

/// Rows of `per_row` buttons.
fn rows(buttons: Vec<Button>, per_row: usize) -> Vec<Vec<Button>> {
    buttons.chunks(per_row).map(<[Button]>::to_vec).collect()
}

/// Providers in OpenCode's order, with how many models each has.
fn providers(models: &[ModelInfo]) -> Vec<(String, usize)> {
    let mut out: Vec<(String, usize)> = Vec::new();
    for m in models {
        match out.iter_mut().find(|(p, _)| *p == m.provider_id) {
            Some((_, n)) => *n += 1,
            None => out.push((m.provider_id.clone(), 1)),
        }
    }
    out
}

fn current_line(current: Option<&ModelRef>) -> String {
    match current {
        Some(c) => format!("Current: {}", label_of(c)),
        None => "No model is set.".into(),
    }
}

/// The first card of `/models`: one button per provider.
pub(super) fn provider_card(models: &[ModelInfo], current: Option<&ModelRef>) -> (String, Vec<Vec<Button>>, Card) {
    let list = providers(models);
    let buttons = list
        .iter()
        .enumerate()
        .map(|(i, (p, n))| {
            let mark = if current.is_some_and(|c| c.provider_id == *p) {
                "✅ "
            } else {
                ""
            };
            let hint = match p.as_str() {
                "anthropic" => " · API key",
                "claude-agent" => " · Claude plan",
                _ => "",
            };
            button(format!("{mark}{p}{hint} ({n})"), format!("c:p:{i}"))
        })
        .collect();
    let text = format!("{}\n\nPick a provider:", current_line(current));
    let card = Card::Providers {
        items: list.into_iter().map(|(p, _)| p).collect(),
    };
    (text, rows(buttons, 2), card)
}

/// One page of a provider's models, with paging and a way back to the providers.
pub(super) fn model_page(
    models: &[ModelInfo],
    provider: &str,
    current: Option<&ModelRef>,
    page: usize,
) -> (String, Vec<Vec<Button>>, Card) {
    let mine: Vec<&ModelInfo> = models.iter().filter(|m| m.provider_id == provider).collect();
    let pages = mine.len().div_ceil(PAGE).max(1);
    let page = page.min(pages - 1);
    let mut out: Vec<Vec<Button>> = mine
        .iter()
        .enumerate()
        .skip(page * PAGE)
        .take(PAGE)
        .map(|(i, m)| {
            let mark = if current.is_some_and(|c| m.matches(c)) {
                "✅ "
            } else {
                ""
            };
            let name = m.name.as_deref().filter(|n| !n.is_empty()).unwrap_or(m.ref_id());
            vec![button(format!("{mark}{name}"), format!("c:m:{i}"))]
        })
        .collect();
    let mut nav = Vec::new();
    if page > 0 {
        nav.push(button("« Prev", format!("c:g:{}", page - 1)));
    }
    nav.push(button("Providers", "c:b:0".into()));
    if page + 1 < pages {
        nav.push(button("Next »", format!("c:g:{}", page + 1)));
    }
    out.push(nav);
    let paging = if pages > 1 {
        format!(" (page {} of {pages})", page + 1)
    } else {
        String::new()
    };
    let text = format!(
        "{}\n\n{}{paging}. Tap a model to switch to it.",
        current_line(current),
        provider_heading(provider)
    );
    let card = Card::Models {
        provider: provider.to_string(),
        items: mine.iter().map(|m| m.label()).collect(),
    };
    (text, out, card)
}

/// The `/effort` card for the current model.
pub(super) fn effort_card(current: &ModelRef, levels: &[&str]) -> (String, Vec<Vec<Button>>, Card) {
    let now = current.variant.as_deref().unwrap_or("default");
    let items: Vec<String> = std::iter::once("default")
        .chain(levels.iter().copied())
        .map(str::to_string)
        .collect();
    let buttons = items
        .iter()
        .enumerate()
        .map(|(i, l)| {
            let mark = if l == now { "✅ " } else { "" };
            button(format!("{mark}{l}"), format!("c:e:{i}"))
        })
        .collect();
    let text = format!("Effort for {}: {now}\n\nTap a level:", label_of(current));
    (text, rows(buttons, 3), Card::Effort { items })
}

/// Number buttons for the `/sessions` list.
pub(super) fn session_buttons(ids: &[String], current: &str) -> (Vec<Vec<Button>>, Card) {
    let buttons = ids
        .iter()
        .enumerate()
        .map(|(i, id)| {
            let mark = if id == current { "✅ " } else { "" };
            button(format!("{mark}{}", i + 1), format!("c:s:{i}"))
        })
        .collect();
    let mut rows = rows(buttons, 5);
    rows.push(vec![button("✖ Close a session…", "c:x:0".into())]);
    (rows, Card::Sessions { items: ids.to_vec() })
}

/// Number buttons for choosing which session to close.
fn close_list_buttons(ids: &[String]) -> Vec<Vec<Button>> {
    let buttons = ids
        .iter()
        .enumerate()
        .map(|(i, _)| button(format!("{}", i + 1), format!("c:e:{i}")))
        .collect();
    let mut out = rows(buttons, 5);
    out.push(vec![button("☑ Select several…", "c:m:0".into())]);
    out
}

/// Toggle buttons for closing several sessions; a ticked number is selected.
fn close_multi_buttons(count: usize, selected: &[usize]) -> Vec<Vec<Button>> {
    let buttons = (0..count)
        .map(|i| {
            let mark = if selected.contains(&i) { "☑ " } else { "☐ " };
            button(format!("{mark}{}", i + 1), format!("c:t:{i}"))
        })
        .collect();
    let mut out = rows(buttons, 5);
    out.push(vec![button("Select all", "c:a:0".into())]);
    out.push(vec![
        button(format!("✖ Close selected ({})", selected.len()), "c:z:0".into()),
        button("Cancel", "c:z:1".into()),
    ]);
    out
}

/// Parse `c:<action>:<n>`.
fn parse_data(data: &str) -> Option<(char, usize)> {
    let rest = data.strip_prefix("c:")?;
    let (action, n) = rest.split_once(':')?;
    let mut chars = action.chars();
    let a = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    Some((a, n.parse().ok()?))
}

impl Card {
    /// Whether tapping button `action`/`n` changes where the person's next message goes or what it runs as: their
    /// current project or session, a session's mode, or a prompt queued by the tap itself. Such a tap has to run on
    /// the poll loop, like `/project` and `/sessions <n>`, so a message that arrives right after it is handled after
    /// it. Decided from the stored card, never from the button's text, so a new card of this kind only has to be
    /// listed here. `current` is the person's current session (closing it moves them to another).
    fn switches_context(&self, action: char, n: usize, current: &str) -> bool {
        use super::chat_tools::ToolAction;
        match (self, action) {
            (Card::Projects { .. }, 'j') | (Card::Sessions { .. }, 's') => true,
            // Confirm (`n == 0`) of a chat-tool card that switches the project or queues a prompt.
            (
                Card::Tool {
                    action: ToolAction::Project { .. } | ToolAction::Ask { .. } | ToolAction::Spawn { .. },
                },
                'q',
            ) => n == 0,
            // "Plan": a prompt sent right after must run in the mode the person chose.
            (Card::Mode { .. }, 'o') => n == 0,
            // The yes/no cards (and their older forms) say for themselves.
            _ => self
                .confirm_parts(action, n)
                .is_some_and(|(a, yes)| yes && a.switches_context(current)),
        }
    }
}

impl Bridge {
    /// Whether this button tap changes where the next message goes (see [`Card::switches_context`]). Only the
    /// person the card belongs to counts, so someone else tapping it can't hold up the poll loop. A card that isn't
    /// stored or doesn't parse is handled off the loop, where it is refused quickly.
    pub(super) fn tap_switches_context(&self, cq: &CallbackQuery) -> bool {
        let (Some(msg), Some((action, n))) = (&cq.message, cq.data.as_deref().and_then(parse_data)) else {
            return false;
        };
        let Some(who) = self.who(cq.from.id) else { return false };
        let Some(stored) = self
            .store
            .get(&card_key(msg.chat.id, msg.message_id))
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str::<Stored>(&s).ok())
        else {
            return false;
        };
        let current = self.current_session(&who).unwrap_or_default();
        stored.user == who.id && stored.card.switches_context(action, n, &current)
    }

    /// Whether a chat answer to `text` gets the "Send to OpenCode" button: only the owner, only where a read-only plan
    /// session may start (their private chat, or a group tied to a project, as with the chat model's `dispatch`), and
    /// only for a message `dispatch_plan` would accept.
    pub(super) fn send_button_applies(&self, who: &Who, chat: i64, text: &str) -> bool {
        let place =
            chat == who.id || (chat < 0 && self.cfg.telegram.group_projects.iter().any(|(id, _, _)| *id == chat));
        who.is_owner()
            && place
            && !text.trim().is_empty()
            && text.chars().count() <= super::dispatch::MAX_TEXT
            && !text.chars().any(super::chat_tools::invisible)
    }

    /// Send a chat answer with the "Send to OpenCode" button on its last message, and remember what the button does.
    pub(super) async fn send_with_send_button(
        &self,
        who: &Who,
        chat: i64,
        reply_to: Option<i64>,
        answer: &str,
        text: &str,
    ) {
        let rows = vec![vec![button(SEND_BUTTON, "c:w:0".into())]];
        let ids = self
            .tg
            .send_markdown_with_buttons(chat, answer, reply_to, &rows)
            .await
            .unwrap_or_else(|e| {
                error!("sending a Telegram message failed: {e}");
                Vec::new()
            });
        if let Some(last) = ids.last() {
            let dir = if chat == who.id {
                self.current_dir(who).unwrap_or_default()
            } else {
                String::new()
            };
            let card = Card::SendToOpenCode {
                text: text.to_string(),
                reply_to: reply_to.unwrap_or(0),
                dir,
            };
            if let Err(e) = self.store.set(&card_key(chat, *last), &stored(who, &card)) {
                error!("cannot store a card: {e:#}");
            }
        }
    }

    /// A tap on "Send to OpenCode": queue the owner's own message, word for word, in a new plan session (the same code
    /// as the chat model's `dispatch`: read-only whatever the owner's build settings, in the current project, or the
    /// group's own project). The tap is the owner's decision; nothing the model wrote is sent.
    #[allow(clippy::too_many_arguments)]
    async fn send_to_opencode_tap(
        &self,
        who: &Who,
        chat: i64,
        message: i64,
        update_id: i64,
        text: &str,
        reply_to: i64,
        dir: &str,
    ) -> Result<()> {
        if !who.is_owner() {
            return self
                .stale(who, chat, message, "Only the bot's owner can use this button.")
                .await;
        }
        // Once per button, even when two taps arrive together (taps run off the poll loop).
        let claim = format!("sendcard:{chat}:{message}");
        if !self.store.claim(&claim)? {
            return Ok(());
        }
        // The question was asked in one project; sending it to another would be a surprise.
        if !dir.is_empty() && self.current_dir(who).ok().as_deref() != Some(dir) {
            if let Err(e) = self.tg.clear_keyboard(chat, message).await {
                warn!("removing a button failed: {e}");
            }
            self.store.delete(&card_key(chat, message))?;
            self.reply_only(
                chat,
                Some(message),
                "You switched project since asking, so nothing was sent. Send it with /ask to work on it where you are now.",
            )
            .await;
            return Ok(());
        }
        let mid = (reply_to > 0).then_some(reply_to);
        match self.dispatch_plan(who, chat, mid, update_id, text, None).await {
            Ok(()) => {
                // The acknowledgement is the bridge's own "Sent to OpenCode (plan, read-only) in <project>" reply.
                if let Err(e) = self.tg.clear_keyboard(chat, message).await {
                    warn!("removing a button failed: {e}");
                }
                self.store.delete(&card_key(chat, message))?;
            }
            Err(why) => {
                // Nothing was sent: say why and keep the button, so it can be tapped again.
                self.store.delete(&claim)?;
                self.reply_only(chat, Some(message), &why).await;
            }
        }
        Ok(())
    }

    /// Send a card and remember what it offers.
    pub(super) async fn send_card(
        &self,
        who: &Who,
        chat: i64,
        reply_to: Option<i64>,
        text: &str,
        rows: &[Vec<Button>],
        card: &Card,
    ) {
        match self.tg.send_card(chat, text, rows, reply_to).await {
            Ok(id) => {
                if let Err(e) = self.store.set(&card_key(chat, id), &stored(who, card)) {
                    error!("cannot store a card: {e:#}");
                }
            }
            Err(e) => error!("sending a Telegram card failed: {e}"),
        }
    }

    pub(super) async fn edit(
        &self,
        who: &Who,
        chat: i64,
        message: i64,
        text: &str,
        rows: &[Vec<Button>],
        card: Option<&Card>,
    ) {
        if let Err(e) = self.tg.edit_card(chat, message, text, rows).await {
            warn!("editing a card failed: {e}");
        }
        let key = card_key(chat, message);
        let res = match card {
            Some(c) => self.store.set(&key, &stored(who, c)),
            None => self.store.delete(&key),
        };
        if let Err(e) = res {
            error!("cannot store a card: {e:#}");
        }
    }

    pub(super) async fn models_card(&self, who: &Who, chat: i64, reply_to: Option<i64>) -> Result<()> {
        let dir = self.current_dir(who)?;
        let models = self.usable_models(who, &dir).await?;
        if models.is_empty() {
            self.reply(
                chat,
                reply_to,
                "OpenCode reports no available models. Connect a provider in OpenCode first.",
            )
            .await;
            return Ok(());
        }
        let current = self
            .session_model(&self.current_session(who)?, &dir)
            .await
            .unwrap_or(None);
        let (text, rows, card) = provider_card(&models, current.as_ref());
        self.send_card(who, chat, reply_to, &text, &rows, &card).await;
        Ok(())
    }

    pub(super) async fn effort_card(&self, who: &Who, chat: i64, reply_to: Option<i64>) -> Result<()> {
        let dir = self.current_dir(who)?;
        let current = self.session_model(&self.current_session(who)?, &dir).await?;
        let models = self.oc.list_models(&dir).await?;
        let levels = current
            .as_ref()
            .and_then(|c| models.iter().find(|m| m.matches(c)))
            .map(|m| m.effort_levels())
            .unwrap_or_default();
        match current {
            Some(c) if !levels.is_empty() => {
                let (text, rows, card) = effort_card(&c, &levels);
                self.send_card(who, chat, reply_to, &text, &rows, &card).await;
            }
            _ => {
                let text = self.effort_inner(who, "").await?;
                self.reply(chat, reply_to, &text).await;
            }
        }
        Ok(())
    }

    /// Whether `/mode` may switch `session` for `who`: their current session, or (for `/mode` sent as a reply to one
    /// of a session's messages) another of their own sessions in their current project.
    pub(super) async fn may_switch(&self, who: &Who, session: &str) -> bool {
        if self.current_session(who).ok().as_deref() == Some(session) {
            return true;
        }
        let Ok(dir) = self.current_dir(who) else { return false };
        self.user_sessions(who, &dir)
            .await
            .is_ok_and(|list| list.iter().any(|s| s.id == session))
    }

    /// `/projects`: one button per configured project (owner only, checked in `dispatch` and again on the tap).
    pub(super) async fn projects_card(&self, who: &Who, chat: i64, reply_to: Option<i64>) -> Result<()> {
        let text = self.projects_text(who, chat)?;
        let current = self.current_dir(who)?;
        // Only the projects this chat may name (in a group: just the one it is tied to).
        let projects = self.nameable_projects(who, chat);
        if projects.is_empty() {
            self.reply_only(chat, reply_to, &text).await;
            return Ok(());
        }
        let names: Vec<String> = projects.iter().map(|(n, _)| n.clone()).collect();
        let buttons = projects
            .iter()
            .enumerate()
            .map(|(i, (name, dir))| {
                let mark = if dir.to_string_lossy() == current { "✅ " } else { "" };
                button(format!("{mark}{name}"), format!("c:j:{i}"))
            })
            .collect();
        self.send_card(
            who,
            chat,
            reply_to,
            &text,
            &rows(buttons, 2),
            &Card::Projects { items: names },
        )
        .await;
        Ok(())
    }

    pub(super) async fn sessions_card(&self, who: &Who, chat: i64, reply_to: Option<i64>) -> Result<()> {
        let text = self.sessions_inner(who, "").await?;
        let dir = self.current_dir(who)?;
        let ids: Vec<String> = self
            .user_sessions(who, &dir)
            .await?
            .into_iter()
            .take(super::commands::SESSIONS_SHOWN)
            .map(|s| s.id)
            .collect();
        if ids.is_empty() {
            self.reply(chat, reply_to, &text).await;
            return Ok(());
        }
        let (rows, card) = session_buttons(&ids, &self.current_session(who)?);
        self.send_card(who, chat, reply_to, &text, &rows, &card).await;
        Ok(())
    }

    /// A button tap. Only the person who asked for the card, in an allowed chat, may use it.
    pub(super) async fn handle_callback(self: &Arc<Self>, cq: CallbackQuery, update_id: i64) {
        let answer = |text: Option<&'static str>| {
            let id = cq.id.clone();
            async move {
                if let Err(e) = self.tg.answer_callback(&id, text).await {
                    warn!("answering a button tap failed: {e}");
                }
            }
        };
        let t = &self.cfg.telegram;
        let Some(msg) = &cq.message else {
            return answer(Some("This card is too old. Send the command again.")).await;
        };
        let chat = msg.chat.id;
        let who = self.who(cq.from.id);
        let chat_ok = (msg.chat.kind == "private" && chat == cq.from.id) || t.allowed_chat_ids.contains(&chat);
        let (Some(who), true) = (who, chat_ok) else {
            return answer(Some("Only people allowed to use this bot can use these buttons.")).await;
        };
        let stored: Option<Stored> = self
            .store
            .get(&card_key(chat, msg.message_id))
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok());
        let (Some(stored), Some((action, n))) = (stored, cq.data.as_deref().and_then(parse_data)) else {
            return answer(Some("This card is no longer valid. Send the command again.")).await;
        };
        if stored.user != who.id {
            return answer(Some("This card belongs to someone else. Send the command yourself.")).await;
        }
        let card = stored.card;
        let who = &who;
        // Stop the client's spinner first; the work below may take a moment.
        answer(None).await;
        if let Err(e) = self.tap(who, chat, msg.message_id, update_id, card, action, n).await {
            self.edit(who, chat, msg.message_id, &super::short_error(&e), &[], None)
                .await;
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn tap(
        self: &Arc<Self>,
        who: &Who,
        chat: i64,
        message: i64,
        update_id: i64,
        card: Card,
        action: char,
        n: usize,
    ) -> Result<()> {
        let stale = "This card is out of date. Send the command again.";
        match (card, action) {
            (Card::Tool { action }, 'q') => self.tool_tap(who, chat, message, update_id, action, n).await,
            (Card::SendToOpenCode { text, reply_to, dir }, 'w') => {
                self.send_to_opencode_tap(who, chat, message, update_id, &text, reply_to, &dir)
                    .await
            }
            (Card::Providers { items }, 'p') => {
                let Some(provider) = items.get(n) else {
                    return self.stale(who, chat, message, stale).await;
                };
                self.show_models(who, chat, message, provider, 0).await
            }
            (Card::Models { provider, .. }, 'g') => self.show_models(who, chat, message, &provider, n).await,
            (Card::Models { .. }, 'b') => {
                let dir = self.current_dir(who)?;
                let models = self.usable_models(who, &dir).await?;
                let current = self
                    .session_model(&self.current_session(who)?, &dir)
                    .await
                    .unwrap_or(None);
                let (text, rows, card) = provider_card(&models, current.as_ref());
                self.edit(who, chat, message, &text, &rows, Some(&card)).await;
                Ok(())
            }
            (Card::Models { items, .. }, 'm') => {
                let Some(label) = items.get(n) else {
                    return self.stale(who, chat, message, stale).await;
                };
                let text = self.model_inner(who, label).await?;
                self.edit(who, chat, message, &text, &[], None).await;
                Ok(())
            }
            (Card::Effort { items }, 'e') => {
                let Some(level) = items.get(n) else {
                    return self.stale(who, chat, message, stale).await;
                };
                let text = self.effort_inner(who, level).await?;
                self.edit(who, chat, message, &text, &[], None).await;
                Ok(())
            }
            (Card::Projects { items }, 'j') => {
                if !who.is_owner() {
                    return self
                        .stale(who, chat, message, "Only the bot's owner can switch projects.")
                        .await;
                }
                let Some(name) = items.get(n) else {
                    return self.stale(who, chat, message, stale).await;
                };
                let text = match self.project_inner(who, name, chat).await {
                    Ok(t) => t,
                    Err(e) => format!("/project failed: {e:#}"),
                };
                self.edit(who, chat, message, &text, &[], None).await;
                Ok(())
            }
            (Card::Sessions { items }, 's') => {
                let Some(id) = items.get(n) else {
                    return self.stale(who, chat, message, stale).await;
                };
                // Switch by position in today's list, so a session that disappeared isn't picked by mistake.
                let dir = self.current_dir(who)?;
                let list = self.user_sessions(who, &dir).await?;
                let text = match list.iter().position(|s| s.id == *id) {
                    Some(i) => self.sessions_inner(who, &(i + 1).to_string()).await?,
                    None => "That session no longer exists. Send /sessions again.".into(),
                };
                self.edit(who, chat, message, &text, &[], None).await;
                Ok(())
            }
            (Card::Status { view }, 'd') => {
                self.show_status_view(who, chat, message, view, super::dash::picked_view(n))
                    .await
            }
            (Card::Dashboard, 'd') => {
                let view = super::dash::View::Dashboard;
                self.show_status_view(who, chat, message, view, super::dash::picked_view(n))
                    .await
            }
            (Card::Sessions { items }, 'x') => {
                let list = self.sessions_inner(who, "").await?;
                let rows = close_list_buttons(&items);
                let text = format!("{list}\n\nWhich session do you want to close?");
                self.edit(who, chat, message, &text, &rows, Some(&Card::CloseList { items }))
                    .await;
                Ok(())
            }
            // `e` is the picker's own letter. `k` is the confirm card's, so a second tap on a picker button can never answer
            // the confirm that replaced it; `k` here is only for picker keyboards sent by an older version.
            (Card::CloseList { items }, 'e' | 'k') => {
                let Some(id) = items.get(n) else {
                    return self.stale(who, chat, message, stale).await;
                };
                let label = self.session_label(id).await;
                let text = format!(
                    "Close {label}?\n\nIt stops its running turn and drops its waiting prompts. The session is \
                     archived, not deleted: its history stays in OpenCode."
                );
                let card = Card::Confirm {
                    action: ConfirmAction::Close {
                        sessions: vec![id.clone()],
                    },
                };
                self.edit(
                    who,
                    chat,
                    message,
                    &text,
                    &confirm_rows("✅ Yes, close it"),
                    Some(&card),
                )
                .await;
                Ok(())
            }
            (Card::CloseList { items }, 'm') => {
                let list = self.sessions_inner(who, "").await?;
                let text = format!("{list}\n\nTap the sessions to close, then \"Close selected\".");
                let rows = close_multi_buttons(items.len(), &[]);
                let card = Card::CloseMulti {
                    items,
                    selected: Vec::new(),
                };
                self.edit(who, chat, message, &text, &rows, Some(&card)).await;
                Ok(())
            }
            (Card::CloseMulti { items, mut selected }, 't' | 'a') => {
                if action == 't' {
                    if n >= items.len() {
                        return self.stale(who, chat, message, stale).await;
                    }
                    match selected.iter().position(|&i| i == n) {
                        Some(p) => {
                            selected.remove(p);
                        }
                        None => selected.push(n),
                    }
                } else {
                    selected = if selected.len() == items.len() {
                        Vec::new()
                    } else {
                        (0..items.len()).collect()
                    };
                }
                let list = self.sessions_inner(who, "").await?;
                let text = format!("{list}\n\nTap the sessions to close, then \"Close selected\".");
                let rows = close_multi_buttons(items.len(), &selected);
                self.edit(
                    who,
                    chat,
                    message,
                    &text,
                    &rows,
                    Some(&Card::CloseMulti { items, selected }),
                )
                .await;
                Ok(())
            }
            (Card::CloseMulti { items, selected }, 'z') => {
                if n != 0 || selected.is_empty() {
                    let text = if n != 0 {
                        "Cancelled. Nothing was closed."
                    } else {
                        "Nothing was selected, so nothing was closed."
                    };
                    self.edit(who, chat, message, text, &[], None).await;
                    return Ok(());
                }
                let mut chosen: Vec<String> = Vec::new();
                for i in selected {
                    if let Some(id) = items.get(i)
                        && !chosen.contains(id)
                    {
                        chosen.push(id.clone());
                    }
                }
                let mut labels = Vec::new();
                for id in &chosen {
                    labels.push(format!("• {}", self.session_label(id).await));
                }
                let text = format!(
                    "Close {} sessions?\n\n{}\n\nEach stops its running turn and drops its waiting prompts. They are \
                     archived, not deleted: their history stays in OpenCode.",
                    chosen.len(),
                    labels.join("\n")
                );
                let card = Card::Confirm {
                    action: ConfirmAction::Close { sessions: chosen },
                };
                self.edit(
                    who,
                    chat,
                    message,
                    &text,
                    &confirm_rows("✅ Yes, close them"),
                    Some(&card),
                )
                .await;
                Ok(())
            }
            (
                card @ (Card::Confirm { .. }
                | Card::CloseConfirm { .. }
                | Card::CloseMultiConfirm { .. }
                | Card::ModeConfirm { .. }
                | Card::Undo { .. }),
                action,
            ) => match card.confirm_parts(action, n) {
                Some((a, yes)) => self.confirm_tap(who, chat, message, a, yes, stale).await,
                None => self.stale(who, chat, message, stale).await,
            },
            (Card::Mode { session }, 'o') if !self.may_switch(who, &session).await => {
                // The session is no longer one of this person's in their current project (they moved to another
                // project since the card was sent, or it was closed).
                self.stale(who, chat, message, stale).await
            }
            (Card::Mode { session }, 'o') => {
                if n == 1 {
                    let (text, rows) = self.confirm_card(who, &session).await;
                    let card = Card::Confirm {
                        action: ConfirmAction::Build { session },
                    };
                    self.edit(who, chat, message, &text, &rows, Some(&card)).await;
                } else {
                    let text = self.switch_mode(who, &session, false).await?;
                    self.edit(who, chat, message, &text, &[], None).await;
                }
                Ok(())
            }
            (
                Card::OpenPr {
                    session,
                    base,
                    head,
                    title,
                    body,
                    since_ms,
                    fingerprint,
                    files,
                },
                'p',
            ) if n == 2 => {
                // Exactly the text a tap would post; the card stays usable.
                let _ = (session, base, head, since_ms, fingerprint);
                self.reply_only(chat, Some(message), &super::pr::full_pr_text(&title, &body))
                    .await;
                if super::pr::files_shown(&files) < files.len() {
                    self.reply_only(chat, Some(message), &super::pr::all_files_text(&files))
                        .await;
                }
                Ok(())
            }
            (
                Card::OpenPr {
                    session,
                    base,
                    head,
                    title,
                    body,
                    since_ms,
                    fingerprint,
                    files,
                },
                'p',
            ) => {
                let key = format!("prtap:{chat}:{message}");
                // One tap per card, recorded before anything runs, so a double tap (or a replayed one) is harmless.
                if !self.store.claim(&key)? {
                    return Ok(());
                }
                if n == 0 {
                    self.edit(who, chat, message, "Working on it…", &[], None).await;
                }
                let text = self
                    .open_pr_tap(
                        who,
                        chat,
                        &session,
                        &base,
                        &head,
                        &title,
                        &body,
                        since_ms,
                        &fingerprint,
                        &files,
                        n == 0,
                    )
                    .await?;
                self.edit(who, chat, message, &text, &[], None).await;
                Ok(())
            }
            _ => self.stale(who, chat, message, stale).await,
        }
    }

    /// The one tap path of every yes/no card. Each action keeps its own re-checks (the session is still the person's,
    /// still the current one, the files unchanged...) in the code it calls; this only says what each answer does.
    async fn confirm_tap(
        &self,
        who: &Who,
        chat: i64,
        message: i64,
        action: ConfirmAction,
        yes: bool,
        stale: &str,
    ) -> Result<()> {
        let text = match action {
            ConfirmAction::Close { sessions } if yes => {
                if let [only] = sessions.as_slice() {
                    self.close_session(who, only).await?
                } else {
                    let mut lines = Vec::new();
                    for id in &sessions {
                        // Each close re-checks that the session is still this person's.
                        match self.close_session(who, id).await {
                            Ok(t) => lines.push(t),
                            Err(e) => lines.push(format!("Could not close a session: {e:#}")),
                        }
                    }
                    lines.join("\n")
                }
            }
            ConfirmAction::Close { .. } => "Cancelled. Nothing was closed.".into(),
            ConfirmAction::Build { session } => {
                // The session may no longer be one of this person's in their current project (they moved to another
                // project since the card was sent, or it was closed).
                if !self.may_switch(who, &session).await {
                    return self.stale(who, chat, message, stale).await;
                }
                if yes {
                    self.switch_mode(who, &session, true).await?
                } else {
                    "Cancelled. The session stays as it was.".into()
                }
            }
            ConfirmAction::Undo { session, message_id } => {
                self.edit(who, chat, message, "Working on it…", &[], None).await;
                self.undo_tap(who, &session, &message_id, yes).await?
            }
        };
        self.edit(who, chat, message, &text, &[], None).await;
        Ok(())
    }

    async fn stale(&self, who: &Who, chat: i64, message: i64, text: &str) -> Result<()> {
        self.edit(who, chat, message, text, &[], None).await;
        Ok(())
    }

    async fn show_models(&self, who: &Who, chat: i64, message: i64, provider: &str, page: usize) -> Result<()> {
        let dir = self.current_dir(who)?;
        let models = self.usable_models(who, &dir).await?;
        let current = self
            .session_model(&self.current_session(who)?, &dir)
            .await
            .unwrap_or(None);
        let (text, rows, card) = model_page(&models, provider, current.as_ref(), page);
        self.edit(who, chat, message, &text, &rows, Some(&card)).await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(provider: &str, id: &str, name: &str) -> ModelInfo {
        serde_json::from_value(serde_json::json!({
            "id": id, "modelID": id, "providerID": provider, "name": name, "variants": []
        }))
        .unwrap()
    }

    fn current() -> ModelRef {
        ModelRef {
            provider_id: "anthropic".into(),
            id: "m3".into(),
            variant: Some("high".into()),
        }
    }

    #[test]
    fn providers_then_paged_models_with_short_callback_data() {
        let mut models = vec![model("claude-agent", "sonnet", "Sonnet")];
        models.extend((0..10).map(|i| model("anthropic", &format!("m{i}"), &format!("Model {i}"))));
        let (text, rows, card) = provider_card(&models, Some(&current()));
        assert!(text.starts_with("Current: anthropic/m3"));
        assert_eq!(rows[0][0], ("claude-agent · Claude plan (1)".into(), "c:p:0".into()));
        assert_eq!(rows[0][1], ("✅ anthropic · API key (10)".into(), "c:p:1".into()));
        assert_eq!(
            card,
            Card::Providers {
                items: vec!["claude-agent".into(), "anthropic".into()]
            }
        );

        let (text, rows, card) = model_page(&models, "anthropic", Some(&current()), 0);
        assert!(text.contains("(page 1 of 2)"), "{text}");
        assert_eq!(rows.len(), PAGE + 1);
        assert_eq!(rows[3][0], ("✅ Model 3".into(), "c:m:3".into()));
        assert_eq!(
            rows[PAGE],
            [
                ("Providers".to_string(), "c:b:0".to_string()),
                ("Next »".into(), "c:g:1".into())
            ]
        );
        let Card::Models { items, .. } = card else { panic!() };
        assert_eq!(items[9], "anthropic/m9");

        let (_, rows, _) = model_page(&models, "anthropic", None, 1);
        assert_eq!(rows[0][0].1, "c:m:8", "indexes stay global across pages");
        assert_eq!(rows.last().unwrap()[0], ("« Prev".into(), "c:g:0".into()));

        for row in &rows {
            for (_, data) in row {
                assert!(data.len() <= 64);
            }
        }
    }

    #[test]
    fn close_multi_buttons_show_ticks_and_count() {
        let rows = close_multi_buttons(3, &[1]);
        assert_eq!(rows[0][0], ("☐ 1".into(), "c:t:0".into()));
        assert_eq!(rows[0][1], ("☑ 2".into(), "c:t:1".into()));
        assert_eq!(rows.last().unwrap()[0], ("✖ Close selected (1)".into(), "c:z:0".into()));
    }

    #[test]
    fn effort_and_sessions_cards() {
        let (text, rows, card) = effort_card(&current(), &["low", "high"]);
        assert_eq!(text, "Effort for anthropic/m3: high\n\nTap a level:");
        assert_eq!(rows[0][2], ("✅ high".into(), "c:e:2".into()));
        assert_eq!(
            card,
            Card::Effort {
                items: vec!["default".into(), "low".into(), "high".into()]
            }
        );
        let ids: Vec<String> = (0..7).map(|i| format!("ses_{i}")).collect();
        let (rows, _) = session_buttons(&ids, "ses_5");
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1][0], ("✅ 6".into(), "c:s:5".into()));
        assert_eq!(rows[2][0], ("✖ Close a session…".into(), "c:x:0".into()));
    }

    #[test]
    fn callback_data_parsing() {
        assert_eq!(parse_data("c:m:12"), Some(('m', 12)));
        assert_eq!(parse_data("c:mm:1"), None);
        assert_eq!(parse_data("x:m:1"), None);
        assert_eq!(parse_data("c:m:-1"), None);
    }
}
