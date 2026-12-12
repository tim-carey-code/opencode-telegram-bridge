//! Queue and session management commands: /queue, /cancel, /retry, /sessions, /model, /models, /effort, /compact, /project.

use anyhow::Result;
use tracing::warn;

use super::{Bridge, NewPrompt, Who};
use crate::config::ModelRef;
use crate::opencode::{ModelInfo, SessionSummary};
use crate::store::{self, State};

/// A one-line preview of a prompt.
/// Most prompts the queue view lists; the rest are counted ("… and N more").
const MAX_QUEUE_LINES: usize = 25;

pub(super) fn preview(text: &str) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    let mut out: String = line.chars().take(60).collect();
    if line.chars().count() > 60 || text.lines().nth(1).is_some() {
        out.push('…');
    }
    out
}

/// Text written by others (a session title comes from the first prompt, which can be an issue anyone filed) made
/// safe to show inside the bridge's own messages: control characters become spaces, invisible ones (bidi overrides,
/// zero-width) are written out as `⟦U+XXXX⟧`, and Markdown punctuation becomes a space so a title can't turn into a
/// link or formatting, and `&` becomes a full-width `＆` so it can't start an HTML entity.
pub(super) fn safe_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if super::chat_tools::invisible(c) {
            out.push_str(&format!("⟦U+{:04X}⟧", c as u32));
        } else if c == '&' {
            // `&#10;` or `&#8238;` would become a line break or a bidi override once the text is rendered as HTML.
            out.push('\u{ff06}');
        } else if c.is_control()
            || matches!(
                c,
                '[' | ']' | '(' | ')' | '*' | '_' | '`' | '~' | '\\' | '<' | '>' | '|'
            )
        {
            out.push(' ');
        } else {
            out.push(c);
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The first line of a session title, clipped and made safe ([`safe_text`]).
pub(super) fn title_text(title: &str) -> String {
    safe_text(&preview(title))
}

pub(super) fn label_of(m: &ModelRef) -> String {
    format!("{}/{}", m.provider_id, m.id)
}

/// Pick a model from `/model <query>`: an exact `provider/model` match wins, then a unique
/// case-insensitive substring match on the label or display name.
pub(super) fn find_model<'a>(models: &'a [ModelInfo], query: &str) -> Result<&'a ModelInfo, Vec<&'a ModelInfo>> {
    let q = query.to_lowercase();
    if let Some(m) = models.iter().find(|m| m.label().to_lowercase() == q) {
        return Ok(m);
    }
    if let Some(m) = models.iter().find(|m| m.ref_id().to_lowercase() == q) {
        return Ok(m);
    }
    let hits: Vec<_> = models
        .iter()
        .filter(|m| {
            m.label().to_lowercase().contains(&q) || m.name.as_deref().unwrap_or("").to_lowercase().contains(&q)
        })
        .collect();
    match hits.as_slice() {
        [one] => Ok(one),
        _ => Err(hits),
    }
}

/// A provider name, with how it is billed where that is not obvious: Anthropic models are reachable both
/// with an API key and through a Claude Code login (Claude Code's Claude Agent provider).
pub(super) fn provider_heading(provider: &str) -> String {
    match provider {
        "anthropic" => "anthropic (API key, billed per token)".into(),
        "claude-agent" => "claude-agent (Claude Code login, uses your Claude plan)".into(),
        p => p.to_string(),
    }
}

/// Most model lines `/models` lists in one reply; past this it shows providers instead.
const MODELS_MAX_LINES: usize = 60;

/// The `/models [filter]` reply: available models grouped by provider, in Claude Code's order, with
/// the session's current model marked. Too many to list shows a per-provider count instead.
pub(super) fn models_text(models: &[ModelInfo], current: Option<&ModelRef>, filter: &str) -> String {
    let q = filter.trim().to_lowercase();
    let hits: Vec<&ModelInfo> = models
        .iter()
        .filter(|m| {
            q.is_empty()
                || m.label().to_lowercase().contains(&q)
                || m.name.as_deref().unwrap_or("").to_lowercase().contains(&q)
        })
        .collect();
    if hits.is_empty() {
        return if q.is_empty() {
            "Claude Code reports no available models. Check that Claude Code is installed and logged in (run `claude` once).".into()
        } else {
            format!("No available model matches {filter:?}. Send /models to see them all.")
        };
    }
    // Group by provider, keeping the order providers first appear in.
    let mut groups: Vec<(&str, Vec<&ModelInfo>)> = Vec::new();
    for m in &hits {
        match groups.iter_mut().find(|(p, _)| *p == m.provider_id) {
            Some((_, list)) => list.push(m),
            None => groups.push((&m.provider_id, vec![m])),
        }
    }
    let footer = "Switch with /model <name>, for example /model haiku.";
    if hits.len() > MODELS_MAX_LINES {
        let providers = if groups.len() == 1 { "provider" } else { "providers" };
        let mut lines = vec![format!("{} models from {} {providers}:", hits.len(), groups.len())];
        for (provider, list) in &groups {
            let mark = if current.is_some_and(|c| c.provider_id == *provider) {
                " ✅"
            } else {
                ""
            };
            lines.push(format!("• {} ({}){mark}", provider_heading(provider), list.len()));
        }
        lines.push(String::new());
        lines.push("Too many to list here. Narrow it with /models <provider> or /models <part of a name>.".into());
        lines.push(footer.into());
        return lines.join("\n");
    }
    let mut lines = Vec::new();
    for (provider, list) in &groups {
        if !lines.is_empty() {
            lines.push(String::new());
        }
        lines.push(format!("{}:", provider_heading(provider)));
        for m in list {
            let mark = if current.is_some_and(|c| m.matches(c)) {
                "✅"
            } else {
                "•"
            };
            let id = m.ref_id();
            match m.name.as_deref().filter(|n| !n.is_empty() && *n != id) {
                Some(name) => lines.push(format!("{mark} {id} ({name})")),
                None => lines.push(format!("{mark} {id}")),
            }
        }
    }
    if let Some(c) = current
        && !hits.iter().any(|m| m.matches(c))
        && q.is_empty()
    {
        lines.push(String::new());
        lines.push(format!("Current model {} is not in Claude Code's list.", label_of(c)));
    }
    lines.push(String::new());
    lines.push(footer.into());
    lines.join("\n")
}

/// How many sessions `/sessions` lists.
pub(super) const SESSIONS_SHOWN: usize = 10;

/// "5m ago" style age of a millisecond timestamp.
pub(super) fn ago(now_ms: f64, then_ms: f64) -> String {
    let mins = ((now_ms - then_ms) / 60_000.0).max(0.0) as u64;
    match mins {
        0 => "just now".into(),
        1..=59 => format!("{mins}m ago"),
        60..=1439 => format!("{}h ago", mins / 60),
        _ => format!("{}d ago", mins / 1440),
    }
}

pub(super) fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as f64)
        .unwrap_or(0.0)
}

/// The `/sessions` reply: this project's bridge sessions, newest activity first, current one marked.
pub(super) fn sessions_text(list: &[SessionSummary], current: &str, project: &str, now_ms: f64) -> String {
    if list.is_empty() {
        return format!("No Telegram sessions in {project} yet.");
    }
    let mut lines = vec![format!("Sessions in {project}:")];
    for (i, s) in list.iter().take(SESSIONS_SHOWN).enumerate() {
        let mut mark = if s.id == current { " ✅" } else { "" }.to_string();
        if s.agent.as_deref() == Some(super::mode::BUILD_AGENT) {
            mark.push_str(" 🔨 build");
        }
        let title = s
            .title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .unwrap_or("(untitled)");
        lines.push(format!(
            "{}. {}{mark} · {}",
            i + 1,
            preview(title),
            ago(now_ms, s.time.updated)
        ));
    }
    if list.len() > SESSIONS_SHOWN {
        lines.push(format!("…and {} older", list.len() - SESSIONS_SHOWN));
    }
    lines.push(String::new());
    lines.push("Switch with /sessions <n>. /new starts another.".into());
    lines.join("\n")
}

impl Bridge {
    /// Prompts not yet finished that `who` may see and cancel: the owner sees everyone's.
    pub(super) fn visible_pending(&self, who: &Who) -> Result<Vec<crate::store::Prompt>> {
        Ok(self
            .store
            .pending()?
            .into_iter()
            .filter(|p| who.is_owner() || who.owns(p.user_id))
            .collect())
    }

    /// Models `who` may use: an admin only sees their allowed providers.
    pub(super) async fn usable_models(&self, who: &Who, dir: &str) -> Result<Vec<ModelInfo>> {
        Ok(self
            .oc
            .list_models(dir)
            .await?
            .into_iter()
            .filter(|m| who.may_use(&m.provider_id))
            .collect())
    }

    /// This person's bridge sessions in `dir` (the owner's include those from before multiple users).
    pub(super) async fn user_sessions(&self, who: &Who, dir: &str) -> Result<Vec<SessionSummary>> {
        Ok(self
            .oc
            .list_sessions(dir)
            .await?
            .into_iter()
            .filter(|s| who.owns(s.telegram_user()))
            .collect())
    }

    /// The queue as seen in `chat`. In a group everyone reads it: the numbering stays the one `/cancel` uses, but a
    /// prompt sent from another chat is not quoted and sessions are not named by their (private) titles.
    pub(super) async fn queue_text(&self, who: &Who, chat: i64) -> Result<String> {
        let private = Self::private_chat(who, chat);
        let pending = self.visible_pending(who)?;
        if pending.is_empty() {
            return Ok("Nothing is running or waiting.".into());
        }
        // Name sessions only when more than one has work.
        let mut labels: Vec<(Option<String>, String)> = Vec::new();
        for p in &pending {
            if private && !labels.iter().any(|(s, _)| *s == p.session_id) {
                let label = match &p.session_id {
                    Some(s) => self.session_label(s).await,
                    None => String::new(),
                };
                labels.push((p.session_id.clone(), label));
            }
        }
        let tag = |p: &crate::store::Prompt| -> String {
            if labels.len() < 2 {
                return String::new();
            }
            labels
                .iter()
                .find(|(s, _)| *s == p.session_id)
                .map(|(_, l)| format!(" · {l}"))
                .unwrap_or_default()
        };
        let quote = |p: &crate::store::Prompt| -> String {
            if private || p.chat_id == chat {
                preview(&p.text)
            } else {
                "(a prompt from another chat)".into()
            }
        };
        let mut lines = Vec::new();
        let mut n = 0;
        let mut hidden = 0;
        for p in &pending {
            // A card is one message: past this many lines the rest is only counted.
            if lines.len() >= MAX_QUEUE_LINES {
                hidden += 1;
                if p.state != State::Active {
                    n += 1;
                }
                continue;
            }
            match p.state {
                State::Active => lines.push(format!("▶ running: {}{}", quote(p), tag(p))),
                _ => {
                    n += 1;
                    lines.push(format!("{n}. {}{}", quote(p), tag(p)));
                }
            }
        }
        if hidden > 0 {
            lines.push(format!("… and {hidden} more"));
        }
        if n > 0 {
            lines.push(String::new());
            lines.push("Drop a waiting prompt with /cancel <n>.".into());
        }
        Ok(lines.join("\n"))
    }

    pub(super) fn cancel(&self, who: &Who, arg: &str) -> Result<String> {
        let Ok(n) = arg.trim().trim_start_matches('#').parse::<usize>() else {
            return Ok("Usage: /cancel <n>, where n is the prompt's number in /queue.".into());
        };
        let waiting: Vec<_> = self
            .visible_pending(who)?
            .into_iter()
            .filter(|p| p.state == State::Queued)
            .collect();
        let Some(p) = n.checked_sub(1).and_then(|i| waiting.get(i)) else {
            return Ok(format!(
                "There is no waiting prompt {n}. {} waiting; see /queue.",
                waiting.len()
            ));
        };
        if self.store.cancel_queued(p.id)? {
            Ok(format!("Cancelled: {}", preview(&p.text)))
        } else {
            Ok("That prompt has already started. Use /stop to interrupt it.".into())
        }
    }

    /// `/cancel stuck`: drop the running prompts that Claude Code is no longer working on (the worker sees the mark,
    /// fails the prompt and moves on). A prompt Claude Code is really running is never touched; use /stop for that.
    pub(super) async fn cancel_stuck(&self, who: &Who) -> Result<String> {
        let mut dropped = 0;
        for p in self.visible_pending(who)? {
            let Some(session) = p.session_id.as_deref() else {
                continue;
            };
            if p.state != State::Active || self.oc.is_running(session).await.unwrap_or(true) {
                continue;
            }
            self.store.set(&super::cancel_key(p.id), "1")?;
            dropped += 1;
        }
        Ok(match dropped {
            0 => {
                "Nothing is stuck: every running prompt is being worked on by Claude Code (use /stop to interrupt one)."
                    .into()
            }
            n => format!("Dropping {n} running prompt(s) that Claude Code is no longer working on."),
        })
    }

    pub(super) async fn retry(&self, who: &Who, update_id: i64, chat: i64, tg_message_id: i64) -> Result<String> {
        let Some(last) = self.store.last_finished(who.id, who.is_owner())? else {
            return Ok("Nothing to retry yet.".into());
        };
        let mut session = match last.session_id.clone() {
            Some(s) => s,
            None => self.current_session(who)?,
        };
        // An admin moved to another project must not re-run an old prompt in the project they no longer have.
        if let Some(g) = &who.guest {
            let dir = self
                .oc
                .get_session(&session)
                .await
                .ok()
                .and_then(|i| i.location)
                .map(|l| l.directory);
            if dir.as_deref() != Some(g.project.1.to_string_lossy().as_ref()) {
                session = self.current_session(who)?;
            }
        }
        let Some(files) = self.store.attachments(last.id)? else {
            return Ok("Can't retry that prompt: the files sent with it were deleted after 7 days.".into());
        };
        let q = self.queue_prompt(
            NewPrompt::text(update_id, chat, tg_message_id, &last.text, &session, who.id).with_files(&files, &[]),
        )?;
        self.wake.notify_one();
        let place = match q.ahead {
            0 => "Nothing ahead of it.".to_string(),
            1 => "1 prompt ahead of it.".to_string(),
            n => format!("{n} prompts ahead of it."),
        };
        Ok(format!("Retrying: {}\n{place}", preview(&last.text)))
    }

    pub(super) async fn sessions_cmd(&self, who: &Who, arg: &str) -> String {
        match self.sessions_inner(who, arg.trim()).await {
            Ok(t) => t,
            Err(e) => format!("/sessions failed: {e:#}"),
        }
    }

    pub(super) async fn sessions_inner(&self, who: &Who, arg: &str) -> Result<String> {
        let dir = self.current_dir(who)?;
        let current = self.current_session(who)?;
        let list = self.user_sessions(who, &dir).await?;
        let project = self
            .cfg
            .opencode
            .projects
            .iter()
            .find(|(_, p)| p.to_string_lossy() == dir)
            .map(|(n, _)| n.clone())
            .unwrap_or_else(|| dir.clone());
        if arg.is_empty() {
            return Ok(sessions_text(&list, &current, &project, now_ms()));
        }
        let Some(target) = arg
            .parse::<usize>()
            .ok()
            .filter(|n| (1..=list.len().min(SESSIONS_SHOWN)).contains(n))
            .map(|n| &list[n - 1])
        else {
            return Ok(format!("There is no session {arg:?}. Send /sessions to see the list."));
        };
        if target.id == current {
            return Ok("Already on that session.".into());
        }
        // Queued prompts keep their own sessions, so switching never has to wait.
        self.store.set(&who.key(store::KEY_SESSION), &target.id)?;
        self.store.set(&who.key(&store::session_key(&dir)), &target.id)?;
        if let Err(e) = self.apply_model(who, &target.id, &dir).await {
            warn!("cannot apply the model to {}: {e:#}", target.id);
        }
        let title = target
            .title
            .as_deref()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or("(untitled)");
        Ok(format!("Switched to session: {}", preview(title)))
    }

    pub(super) async fn models_cmd(&self, who: &Who, arg: &str) -> String {
        match self.models_inner(who, arg.trim()).await {
            Ok(t) => t,
            Err(e) => format!("/models failed: {e:#}"),
        }
    }

    async fn models_inner(&self, who: &Who, arg: &str) -> Result<String> {
        let dir = self.current_dir(who)?;
        let models = self.usable_models(who, &dir).await?;
        let current = match self.current_session(who) {
            Ok(session) => self.session_model(&session, &dir).await.unwrap_or_else(|e| {
                warn!("cannot read the session's model: {e:#}");
                None
            }),
            Err(_) => None,
        };
        Ok(models_text(&models, current.as_ref(), arg))
    }

    pub(super) async fn model_cmd(&self, who: &Who, arg: &str) -> String {
        match self.model_inner(who, arg.trim()).await {
            Ok(t) => t,
            Err(e) => format!("/model failed: {e:#}"),
        }
    }

    pub(super) async fn model_inner(&self, who: &Who, arg: &str) -> Result<String> {
        let dir = self.current_dir(who)?;
        let session = self.current_session(who)?;
        if arg.is_empty() {
            let current = self.session_model(&session, &dir).await?;
            let Some(m) = current else {
                return Ok("No model is set and Claude Code reports no default.".into());
            };
            let effort = m.variant.as_deref().unwrap_or("default");
            return Ok(format!(
                "Model: {}\nEffort: {effort}\n\nSwitch with /model <name> (for example /model haiku), or /model default for the configured one.",
                label_of(&m)
            ));
        }
        if arg.eq_ignore_ascii_case("default") || arg.eq_ignore_ascii_case("reset") {
            self.store.delete(&who.key(store::KEY_MODEL))?;
            self.store.delete(&who.key(store::KEY_EFFORT))?;
            self.apply_model(who, &session, &dir).await?;
            let now = self.session_model(&session, &dir).await?;
            return Ok(format!(
                "Back to the configured model: {}.",
                now.map(|m| label_of(&m))
                    .unwrap_or_else(|| "Claude Code's default".into())
            ));
        }
        let models = self.usable_models(who, &dir).await?;
        let chosen = match find_model(&models, arg) {
            Ok(m) => m,
            Err(hits) if hits.is_empty() => {
                return Ok(format!(
                    "No available model matches {arg:?}. Try a provider/model name."
                ));
            }
            Err(hits) => {
                let mut names: Vec<_> = hits.iter().map(|m| m.label()).collect();
                names.sort();
                names.dedup();
                let more = names.len().saturating_sub(15);
                names.truncate(15);
                let mut text = format!("Several models match {arg:?}:\n{}", names.join("\n"));
                if more > 0 {
                    text.push_str(&format!("\n…and {more} more"));
                }
                text.push_str("\n\nSend /model with the full provider/model name.");
                return Ok(text);
            }
        };
        let label = format!("{}/{}", chosen.provider_id, chosen.ref_id());
        if let Some(effort) = self.store.get(&who.key(store::KEY_EFFORT))?
            && !chosen.effort_levels().contains(&effort.as_str())
        {
            self.store.delete(&who.key(store::KEY_EFFORT))?;
        }
        self.store.set(&who.key(store::KEY_MODEL), &label)?;
        self.apply_model(who, &session, &dir).await?;
        let running = self.oc.is_running(&session).await.unwrap_or(false);
        let mut text = format!("Switched to {label}.");
        if running {
            text.push_str(" It applies from the running turn's next model call.");
        }
        let levels = chosen.effort_levels();
        if !levels.is_empty() {
            text.push_str(&format!("\nEffort levels: {}", levels.join(", ")));
        }
        Ok(text)
    }

    pub(super) async fn effort_cmd(&self, who: &Who, arg: &str) -> String {
        match self.effort_inner(who, arg.trim()).await {
            Ok(t) => t,
            Err(e) => format!("/effort failed: {e:#}"),
        }
    }

    pub(super) async fn effort_inner(&self, who: &Who, arg: &str) -> Result<String> {
        let dir = self.current_dir(who)?;
        let session = self.current_session(who)?;
        let Some(current) = self.session_model(&session, &dir).await? else {
            return Ok("No model is set, so there is no effort to change. Pick one with /model.".into());
        };
        let models = self.oc.list_models(&dir).await?;
        let info = models.iter().find(|m| m.matches(&current));
        let levels: Vec<&str> = info.map(|m| m.effort_levels()).unwrap_or_default();
        let level = arg.to_lowercase();
        if level.is_empty() {
            let now = current.variant.as_deref().unwrap_or("default");
            if levels.is_empty() {
                return Ok(format!("{} has no effort levels to choose from.", label_of(&current)));
            }
            return Ok(format!(
                "Effort: {now} ({})\nLevels: {}\n\nSet with /effort <level>, or /effort default.",
                label_of(&current),
                levels.join(", ")
            ));
        }
        if level == "default" || level == "reset" {
            self.store.delete(&who.key(store::KEY_EFFORT))?;
            let m = ModelRef {
                variant: None,
                ..current
            };
            self.oc.set_model(&session, &m).await?;
            return Ok(format!("Effort back to the default for {}.", label_of(&m)));
        }
        if !levels.contains(&level.as_str()) {
            return Ok(if levels.is_empty() {
                format!("{} has no effort levels to choose from.", label_of(&current))
            } else {
                format!(
                    "{level:?} isn't a level for {}. Levels: {}",
                    label_of(&current),
                    levels.join(", ")
                )
            });
        }
        self.store.set(&who.key(store::KEY_EFFORT), &level)?;
        let m = ModelRef {
            variant: Some(level.clone()),
            ..current
        };
        self.oc.set_model(&session, &m).await?;
        Ok(format!("Effort set to {level} for {}.", label_of(&m)))
    }

    pub(super) async fn compact(&self, who: &Who, update_id: i64) -> String {
        let session = match self.current_session(who) {
            Ok(s) => s,
            Err(e) => return format!("/compact failed: {e:#}"),
        };
        match self.oc.compact(&session, &format!("msg_telegram_compact_{update_id}")).await {
            Ok(()) => "Compaction requested. Claude Code summarises the session's history once current work ends, before the next prompt.".into(),
            Err(e) => format!("/compact failed: {e}"),
        }
    }

    pub(super) async fn project_cmd(&self, who: &Who, arg: &str, chat: i64) -> String {
        match self.project_inner(who, arg.trim(), chat).await {
            Ok(t) => t,
            Err(e) => format!("/project failed: {e:#}"),
        }
    }

    /// Whether a reply in `chat` may name folders and every project: only the owner's private chat. Anywhere others
    /// can read (a group) only the project that group is tied to is named, never a folder.
    pub(super) fn private_chat(who: &Who, chat: i64) -> bool {
        chat == who.id
    }

    /// The projects a reply in `chat` may name: all of them in the owner's private chat, in a group only the one that
    /// group is tied to (`telegram.group_projects`), like the where-am-I line.
    pub(super) fn nameable_projects(&self, who: &Who, chat: i64) -> Vec<&(String, std::path::PathBuf)> {
        let all = &self.cfg.opencode.projects;
        if Self::private_chat(who, chat) {
            return all.iter().collect();
        }
        let tied = self.cfg.telegram.group_projects.iter().find(|(id, _, _)| *id == chat);
        all.iter()
            .filter(|(_, dir)| tied.is_some_and(|(_, _, d)| d == dir))
            .collect()
    }

    /// A project list (the current one marked), folders only in the private chat.
    fn project_lines(&self, who: &Who, chat: i64, current: &str) -> Vec<String> {
        let private = Self::private_chat(who, chat);
        self.nameable_projects(who, chat)
            .into_iter()
            .map(|(name, dir)| {
                let mark = if dir.to_string_lossy() == current { "▶" } else { "•" };
                if private {
                    format!("{mark} {name} ({})", dir.display())
                } else {
                    format!("{mark} {name}")
                }
            })
            .collect()
    }

    /// The project list for `/projects`.
    pub(super) fn projects_text(&self, who: &Who, chat: i64) -> Result<String> {
        let current = self.current_dir(who)?;
        let lines = self.project_lines(who, chat, &current);
        if lines.is_empty() {
            return Ok(
                "This group isn't tied to a project, so no project names are shown here. Use your private chat with the bot."
                    .into(),
            );
        }
        Ok(format!("Projects:\n{}\n\nTap one to switch.", lines.join("\n")))
    }

    pub(super) async fn project_inner(&self, who: &Who, arg: &str, chat: i64) -> Result<String> {
        let projects = &self.cfg.opencode.projects;
        let current = self.current_dir(who)?;
        let list = || self.project_lines(who, chat, &current).join("\n");
        if arg.is_empty() {
            // In a group only the project that group is tied to is named.
            let named = self.nameable_projects(who, chat);
            let name = match named.iter().find(|(_, d)| d.to_string_lossy() == current) {
                Some((n, _)) => n.as_str(),
                None if Self::private_chat(who, chat) => current.as_str(),
                None => "(not shown in a group)",
            };
            let hint = if projects.len() > 1 {
                "Send /projects to pick another with a tap, or /project <name> to switch by name."
            } else {
                "Add more under [opencode.projects] in the bridge config to switch between them."
            };
            return Ok(format!("Current project: {name}\n\n{hint}"));
        }
        let Some((name, dir)) = projects.iter().find(|(n, _)| n.eq_ignore_ascii_case(arg)) else {
            let lines = list();
            return Ok(if lines.is_empty() {
                format!("No project named {arg:?}.")
            } else {
                format!("No project named {arg:?}.\n\nProjects:\n{lines}")
            });
        };
        let dir = dir.to_string_lossy().into_owned();
        if dir == current {
            return Ok(format!("Already on {name}."));
        }
        // Each project keeps its own session; reuse it when it still exists.
        let mut resumed = false;
        let session = match self.store.get(&who.key(&store::session_key(&dir)))? {
            Some(id) => match self.oc.get_session(&id).await {
                Ok(_) => {
                    resumed = true;
                    id
                }
                Err(e) if e.is_not_found() => self.create_session(who, &dir).await?,
                Err(e) => return Err(e.into()),
            },
            None => self.create_session(who, &dir).await?,
        };
        self.store.set(&who.key(store::KEY_SESSION), &session)?;
        self.store.set(store::KEY_PROJECT, &dir)?;
        self.store.set(&who.key(&store::session_key(&dir)), &session)?;
        if let Err(e) = self.apply_model(who, &session, &dir).await {
            warn!("cannot apply the model in {dir}: {e:#}");
        }
        let at = if Self::private_chat(who, chat) {
            format!(" ({dir})")
        } else {
            String::new()
        };
        Ok(format!(
            "Switched to {name}{at}, {} session.",
            if resumed { "resuming its" } else { "with a new" }
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::parse_model_label as parse_label;

    fn model(provider: &str, id: &str, name: &str) -> ModelInfo {
        serde_json::from_value(serde_json::json!({
            "id": id, "modelID": id, "providerID": provider, "name": name,
            "variants": [{"id": "default"}, {"id": "low"}, {"id": "high"}]
        }))
        .unwrap()
    }

    #[test]
    fn finds_models_by_label_id_or_unique_substring() {
        let models = vec![
            model("anthropic", "claude-sonnet-5-5", "Claude Sonnet 5.5"),
            model("anthropic", "claude-haiku-5-5", "Claude Haiku 5.5"),
            model("openai", "gpt-6.2-sol", "GPT-6.2 Sol"),
        ];
        assert_eq!(
            find_model(&models, "anthropic/claude-haiku-5-5").unwrap().ref_id(),
            "claude-haiku-5-5"
        );
        assert_eq!(find_model(&models, "gpt-6.2-sol").unwrap().provider_id, "openai");
        assert_eq!(find_model(&models, "haiku").unwrap().ref_id(), "claude-haiku-5-5");
        assert_eq!(find_model(&models, "Sonnet 5.5").unwrap().ref_id(), "claude-sonnet-5-5");
        assert_eq!(find_model(&models, "claude").unwrap_err().len(), 2);
        assert!(find_model(&models, "llama").unwrap_err().is_empty());
        assert_eq!(models[0].effort_levels(), ["low", "high"]);
    }

    #[test]
    fn models_are_grouped_by_provider_with_the_current_one_marked() {
        let models = vec![
            model("anthropic", "claude-sonnet-5-5", "Claude Sonnet 5.5"),
            model("openai", "gpt-6.2", "gpt-6.2"),
            model("anthropic", "claude-haiku-5-5", "Claude Haiku 5.5"),
        ];
        let current = ModelRef {
            provider_id: "anthropic".into(),
            id: "claude-sonnet-5-5".into(),
            variant: None,
        };
        assert_eq!(
            models_text(&models, Some(&current), ""),
            "anthropic (API key, billed per token):\n✅ claude-sonnet-5-5 (Claude Sonnet 5.5)\n• claude-haiku-5-5 (Claude Haiku 5.5)\n\n\
             openai:\n• gpt-6.2\n\nSwitch with /model <name>, for example /model haiku."
        );
        assert!(
            models_text(&models, None, "HAIKU")
                .starts_with("anthropic (API key, billed per token):\n• claude-haiku-5-5")
        );
        assert!(models_text(&models, None, "llama").starts_with("No available model matches"));

        let many: Vec<_> = (0..70).map(|i| model("openrouter", &format!("m{i}"), "")).collect();
        let text = models_text(&many, None, "");
        assert!(
            text.starts_with("70 models from 1 provider:\n• openrouter (70)"),
            "{text}"
        );
    }

    #[test]
    fn sessions_are_listed_newest_first_with_the_current_one_marked() {
        let summary = |id: &str, title: Option<&str>, updated: f64| -> SessionSummary {
            serde_json::from_value(serde_json::json!({
                "id": id, "title": title, "time": {"created": 0, "updated": updated},
                "metadata": {"createdBy": "opencode-telegram"}
            }))
            .unwrap()
        };
        let now = 10.0 * 86_400_000.0;
        let list = [
            summary("ses_b", Some("Fix the login bug"), now - 5.0 * 60_000.0),
            summary("ses_a", None, now - 3.0 * 86_400_000.0),
        ];
        assert_eq!(
            sessions_text(&list, "ses_a", "myproject", now),
            "Sessions in myproject:\n1. Fix the login bug · 5m ago\n2. (untitled) ✅ · 3d ago\n\n\
             Switch with /sessions <n>. /new starts another."
        );
        assert_eq!(
            sessions_text(&[], "x", "myproject", now),
            "No Telegram sessions in myproject yet."
        );
        let other: SessionSummary = serde_json::from_value(serde_json::json!({
            "id": "ses_tui", "time": {"created": 0, "updated": 0}, "metadata": {}
        }))
        .unwrap();
        assert!(!other.is_from_bridge() && list[0].is_from_bridge());
    }

    #[test]
    fn text_written_by_others_cannot_become_markup_or_hidden_characters() {
        assert_eq!(safe_text("[a](https://x.example) _b_ `c`"), "a https://x.example b c");
        assert_eq!(safe_text("x\u{202e}y\nz"), "x⟦U+202E⟧y z");
        // An entity would be decoded when the answer is rendered as HTML: a line break, a bidi override.
        let t = safe_text("a&#10;b &#8238;c &amp; d");
        assert!(!t.contains('&'), "{t}");
        assert_eq!(t, "a＆#10;b ＆#8238;c ＆amp; d");
    }

    #[test]
    fn previews_and_labels() {
        assert_eq!(preview("short"), "short");
        assert_eq!(preview("line one\nline two"), "line one…");
        assert_eq!(preview(&"x".repeat(100)).chars().count(), 61);
        let m = parse_label("ollama/qwen/qwen3:9b").unwrap();
        assert_eq!((m.provider_id.as_str(), m.id.as_str()), ("ollama", "qwen/qwen3:9b"));
        assert!(parse_label("nope").is_none());
    }
}
