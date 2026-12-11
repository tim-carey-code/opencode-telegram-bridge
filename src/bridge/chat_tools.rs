//! A few bridge tools for the owner's chat model (`[ollama] tools = true`).
//!
//! The chat model can look at what the bridge already shows the owner (`overview`, `list_projects`,
//! `recent_activity`) and can
//! *propose* four actions that already exist as commands: send a prompt to OpenCode (`/ask`), start a session
//! (`/spawn`), stop work (`/stop`) and switch project (`/project`). A proposal never does anything by itself: it
//! sends the owner a card, written by the bridge, that shows the exact action; only the owner's tap runs it, with
//! the same code as the command and the same checks. So a confused or tricked model can at worst put a card in
//! front of the owner, who reads what it would do.
//!
//! Limits that hold whatever the model says: owner only, in the owner's private chat only (never a group, never an
//! admin); no file, shell or git access; arguments are validated (a project must be a configured one, a prompt is
//! at most [`MAX_PROMPT_CHARS`] so the card can show all of it); one proposal per message; tool results are clipped
//! and are untrusted text that goes only back to the model.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::cards::Card;
use super::{Bridge, Who};
use crate::ollama::ToolCall;

/// Rounds of "model calls tools, bridge answers" before the model must give a text answer.
pub(super) const MAX_ROUNDS: usize = 4;
/// The longest prompt the model may propose: the card shows all of it.
const MAX_PROMPT_CHARS: usize = 1500;
/// The most of a tool result handed back to the model.
const MAX_RESULT_CHARS: usize = 2000;

/// What a confirmation card does when tapped. Stored with the card, never rebuilt from button data.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(super) enum ToolAction {
    /// `/ask` in the session that was current when the card was made, in the mode the card showed.
    Ask {
        prompt: String,
        session: String,
        build: bool,
    },
    /// `/spawn <prompt>` in the project the card named.
    Spawn { prompt: String, project: String },
    /// `/stop`, or `/stop all`.
    Stop { all: bool },
    /// `/project <name>`.
    Project { name: String },
}

fn spec(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({"type": "function", "function": {
        "name": name,
        "description": description,
        "parameters": {"type": "object", "properties": properties, "required": required},
    }})
}

/// Where the tools are offered. Only the owner gets any (and only with `[ollama] tools = true`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Scope {
    /// The owner's private chat: every tool.
    Private,
    /// The owner in an allowed group, where others read the answers: only `dispatch`, for the project the group is tied to. The
    /// activity, session and project tools, and the confirm cards, stay in the private chat so nothing of a project the
    /// group wasn't about is read out to it.
    Group,
}

/// The `dispatch` tool. It takes no text: the bridge sends the person's own message, word for word.
fn dispatch_spec(scope: Scope) -> Value {
    let description = "Send the person's own message, as written, to a read-only OpenCode session (reviews, questions, investigating). No confirmation.";
    match scope {
        Scope::Private => spec(
            "dispatch",
            description,
            json!({"project": {"type": "string", "description": "A project name; the current project if left out"}}),
            &[],
        ),
        Scope::Group => spec("dispatch", description, json!({}), &[]),
    }
}

/// The tools offered to the model: kept few, with short descriptions, so a small model copes.
pub(super) fn specs(scope: Scope) -> Vec<Value> {
    if scope == Scope::Group {
        return vec![dispatch_spec(scope)];
    }
    let prompt = json!({"prompt": {"type": "string", "description": "The request, as a clear prompt"}});
    vec![
        spec(
            "overview",
            "Show the sessions, what each is doing, the queue and recent errors.",
            json!({}),
            &[],
        ),
        spec(
            "list_projects",
            "List the project names and the current one.",
            json!({}),
            &[],
        ),
        spec(
            "recent_activity",
            "Show a project's recent commits, pull requests and bot sessions.",
            json!({"project": {"type": "string", "description": "A project name; the current project if left out"}}),
            &[],
        ),
        dispatch_spec(scope),
        spec(
            "ask_opencode",
            "Send a coding, planning or building request to the coding assistant in the current session (asks the owner to confirm).",
            prompt.clone(),
            &["prompt"],
        ),
        spec(
            "start_session",
            "Start a new, separate coding session for a task (asks the owner to confirm).",
            prompt,
            &["prompt"],
        ),
        spec(
            "stop_work",
            "Interrupt the running turn, or all running turns (asks the owner to confirm).",
            json!({"all": {"type": "boolean", "description": "true to stop every running turn"}}),
            &[],
        ),
        spec(
            "switch_project",
            "Switch the current project (asks the owner to confirm).",
            json!({"name": {"type": "string", "description": "A project name from list_projects"}}),
            &["name"],
        ),
    ]
}

/// A tool result as handed to the model: plain text, clipped.
fn clip(text: &str) -> String {
    let clean: String = text.chars().filter(|c| *c == '\n' || !c.is_control()).collect();
    if clean.chars().count() <= MAX_RESULT_CHARS {
        return clean;
    }
    let mut cut: String = clean.chars().take(MAX_RESULT_CHARS).collect();
    cut.push_str("\n(cut short)");
    cut
}

fn text_arg(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        // Plain text only: no escape sequences or other control characters (newlines and tabs are fine).
        .map(|s| {
            s.chars()
                .filter(|c| matches!(c, '\n' | '\t') || !c.is_control())
                .collect::<String>()
                .trim()
                .to_string()
        })
        .filter(|s| !s.is_empty())
}

/// Characters that show nothing on a card but still reach the coding model: format characters (zero-width and
/// bidi controls, soft hyphen, word joiners), variation selectors and the invisible "tag" copy of ASCII.
pub(super) fn invisible(c: char) -> bool {
    matches!(c as u32,
        0x00AD | 0x0600..=0x0605 | 0x061C | 0x06DD | 0x070F | 0x180E | 0x200B..=0x200F | 0x202A..=0x202E
        | 0x2060..=0x206F | 0xFE00..=0xFE0F | 0xFEFF | 0xFFF9..=0xFFFB | 0xE0000..=0xE0FFF)
}

/// Trailing spaces off every line and at most one blank line in a row, so padding can't push text off the card.
fn tidy(text: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for line in text.lines().map(str::trim_end) {
        if line.is_empty() && out.last().is_none_or(|l| l.is_empty()) {
            continue;
        }
        out.push(line);
    }
    out.join("\n").trim().to_string()
}

/// A proposed prompt, or what to tell the model when it can't be used. What the card shows is exactly what is sent.
fn prompt_arg(args: &Value) -> Result<String, String> {
    let Some(p) = text_arg(args, "prompt") else {
        return Err("A prompt is required.".into());
    };
    if p.chars().any(invisible) {
        return Err(
            "That prompt contains invisible characters, so it can't be shown on a card. Tell the owner to \
                    send it with /ask."
                .into(),
        );
    }
    let p = tidy(&p);
    if p.chars().count() > MAX_PROMPT_CHARS {
        return Err(format!(
            "That prompt is too long (limit {MAX_PROMPT_CHARS} characters). Tell the owner to send it with /ask."
        ));
    }
    Ok(p)
}

/// What has happened so far while answering one message.
#[derive(Default)]
pub(super) struct Exchange {
    /// The owner's own message: the Telegram update it came in, and its text exactly as written (what `dispatch` sends).
    pub update_id: i64,
    pub text: String,
    /// The message was handed to a read-only OpenCode session (the bridge has told the owner; nothing more to say).
    pub dispatched: bool,
    /// A card was already sent for this message (one at a time).
    pub proposed: bool,
    /// Text from GitHub (fetched by the bridge) was put in front of the model for this message.
    pub github: bool,
}

impl Bridge {
    /// Which tools the chat model may use in this chat: none unless `[ollama] tools` is on and the sender is the owner.
    pub(super) fn tool_scope(&self, who: &Who, chat: i64) -> Option<Scope> {
        let on = self.chat.as_ref().is_some_and(|c| c.tools_enabled());
        if !on || !who.is_owner() {
            return None;
        }
        // Groups have negative chat IDs; `intake` already only lets the owner into the allowed ones. A group gets
        // `dispatch` only when it is tied to a project (`telegram.group_projects`): its work runs there, never in
        // whatever project the owner last picked in the private chat.
        if chat == who.id {
            Some(Scope::Private)
        } else if chat < 0 && self.cfg.telegram.group_projects.iter().any(|(id, _, _)| *id == chat) {
            Some(Scope::Group)
        } else {
            None
        }
    }

    /// Run one tool call from the chat model. `ex` records what this message has already caused.
    pub(super) async fn run_tool(
        &self,
        who: &Who,
        chat: i64,
        reply_to: Option<i64>,
        call: &ToolCall,
        ex: &mut Exchange,
    ) -> String {
        // Defence in depth: `chat_turn` only offers tools to the owner, and in a group only `dispatch`.
        let Some(scope) = self.tool_scope(who, chat) else {
            return "Tools are not available here.".into();
        };
        if scope == Scope::Group && call.name != "dispatch" {
            return "That tool is not available in a group chat.".into();
        }
        if ex.dispatched {
            return "This message was already sent to OpenCode. Nothing more to do.".into();
        }
        let args = &call.arguments;
        let out = match call.name.as_str() {
            "overview" => self
                .dashboard_text(who)
                .await
                .unwrap_or_else(|e| format!("Could not read the overview: {e:#}")),
            "list_projects" => self.project_names(who),
            "dispatch" => {
                if ex.proposed {
                    return "A confirmation card is already waiting for this message; don't also dispatch it.".into();
                }
                // The text is the owner's own message, never anything the model wrote; the project only picks among
                // the configured ones (the group's current project only).
                let project = if scope == Scope::Private {
                    text_arg(args, "project")
                } else {
                    None
                };
                match self
                    .dispatch_plan(who, chat, reply_to, ex.update_id, &ex.text, project.as_deref())
                    .await
                {
                    Ok(()) => {
                        ex.dispatched = true;
                        "Sent. The owner has been told.".into()
                    }
                    Err(e) => e,
                }
            }
            "recent_activity" => {
                ex.github = true;
                self.activity_tool(who, text_arg(args, "project").as_deref()).await
            }
            "ask_opencode" | "start_session" | "stop_work" | "switch_project" => {
                if ex.proposed {
                    return "Only one action can wait for confirmation at a time. Say you will do the rest after \
                            the owner confirms this one."
                        .into();
                }
                let action = match call.name.as_str() {
                    "ask_opencode" => match (prompt_arg(args), self.current_session(who)) {
                        (Err(e), _) => Err(e),
                        (Ok(_), Err(e)) => Err(e.to_string()),
                        (Ok(prompt), Ok(session)) => match self.is_build(&session).await {
                            Ok(build) => Ok(ToolAction::Ask { prompt, session, build }),
                            Err(_) => Err("OpenCode is not reachable right now.".into()),
                        },
                    },
                    "start_session" => prompt_arg(args).and_then(|prompt| {
                        self.current_project_name(who)
                            .map(|project| ToolAction::Spawn { prompt, project })
                            .ok_or_else(|| "The current project is not a configured one.".to_string())
                    }),
                    "stop_work" => Ok(ToolAction::Stop {
                        all: args.get("all").and_then(Value::as_bool).unwrap_or(false),
                    }),
                    _ => self.project_arg(args).map(|name| ToolAction::Project { name }),
                };
                match action {
                    Err(e) => e,
                    Ok(action) => {
                        ex.proposed = true;
                        self.propose(who, chat, reply_to, action, ex.github).await;
                        "A confirmation card was sent to the owner. Nothing has happened yet: tell them to tap \
                         Confirm, and do not say it is done."
                            .into()
                    }
                }
            }
            other => format!("There is no tool named {other:?}."),
        };
        clip(&out)
    }

    /// Project names (never folders), the current one marked.
    fn project_names(&self, who: &Who) -> String {
        let current = self.current_dir(who).unwrap_or_default();
        self.cfg
            .opencode
            .projects
            .iter()
            .map(|(name, dir)| {
                let mark = if dir.to_string_lossy() == current {
                    " (current)"
                } else {
                    ""
                };
                format!("{name}{mark}")
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// A configured project's name, matched without regard to case.
    fn project_arg(&self, args: &Value) -> Result<String, String> {
        let Some(wanted) = text_arg(args, "name") else {
            return Err("A project name is required.".into());
        };
        match self
            .cfg
            .opencode
            .projects
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(&wanted))
        {
            Some((name, _)) => Ok(name.clone()),
            None => Err(format!(
                "There is no project {wanted:?}. The projects are: {}",
                self.cfg
                    .opencode
                    .projects
                    .iter()
                    .map(|(n, _)| n.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }

    /// The configured name of the project the owner is in.
    fn current_project_name(&self, who: &Who) -> Option<String> {
        let dir = self.current_dir(who).ok()?;
        self.cfg
            .opencode
            .projects
            .iter()
            .find(|(_, p)| p.to_string_lossy() == dir)
            .map(|(n, _)| n.clone())
    }

    /// The card's mode line: build can edit files and (for the owner) run commands, so the card must say so.
    fn mode_text(&self, who: &Who, build: bool) -> String {
        if build {
            format!("Mode: 🔨 build ({})", who.build_level().describe())
        } else {
            "Mode: 📝 plan (read-only)".to_string()
        }
    }

    /// Send the owner a card for `action`. The text is written here, from the validated action.
    async fn propose(&self, who: &Who, chat: i64, reply_to: Option<i64>, action: ToolAction, after_github: bool) {
        let mut text = match &action {
            ToolAction::Ask { prompt, session, build } => format!(
                "The chat assistant wants to send this to OpenCode.\nProject: {}\nSession: {}\n{}\n\n{prompt}",
                self.current_project_name(who).unwrap_or_else(|| "?".into()),
                self.session_label(session).await,
                self.mode_text(who, *build)
            ),
            ToolAction::Spawn { prompt, project } => format!(
                "The chat assistant wants to start a new OpenCode session.\nProject: {project}\n{}\n\n{prompt}",
                self.mode_text(who, self.starts_in_build(who))
            ),
            ToolAction::Stop { all: false } => "The chat assistant wants to interrupt the current turn.".to_string(),
            ToolAction::Stop { all: true } => "The chat assistant wants to interrupt every running turn.".to_string(),
            ToolAction::Project { name } => format!("The chat assistant wants to switch the project to {name}."),
        };
        if after_github {
            // Text on GitHub is written by other people; make sure the owner asked for this.
            text.push_str(
                "\n\n⚠️ Proposed right after reading GitHub activity, which others write. Confirm only if you asked for this.",
            );
        }
        let rows = vec![vec![
            ("✅ Confirm".to_string(), "c:q:0".to_string()),
            ("Cancel".to_string(), "c:q:1".to_string()),
        ]];
        self.send_card(who, chat, reply_to, &text, &rows, &Card::Tool { action })
            .await;
    }

    /// A tap on a confirmation card: `n` is 0 for Confirm and 1 for Cancel. Runs the same code as the command.
    pub(super) async fn tool_tap(
        &self,
        who: &Who,
        chat: i64,
        message: i64,
        update_id: i64,
        action: ToolAction,
        n: usize,
    ) -> Result<()> {
        if !who.is_owner() {
            self.edit(who, chat, message, "Only the bot's owner can confirm this.", &[], None)
                .await;
            return Ok(());
        }
        // Once per card, even when two taps arrive together (taps run off the poll loop).
        if !self.store.claim(&format!("toolcard:{chat}:{message}"))? {
            return Ok(());
        }
        if n != 0 {
            self.edit(who, chat, message, "Cancelled. Nothing was done.", &[], None)
                .await;
            return Ok(());
        }
        self.edit(who, chat, message, "Working on it…", &[], None).await;
        let done = match action {
            ToolAction::Ask { prompt, session, build } => {
                if !self.may_switch(who, &session).await {
                    "That session is gone. Ask again.".to_string()
                } else if self.is_build(&session).await.ok() != Some(build) {
                    "That session's mode changed since the card was made. Ask again.".to_string()
                } else {
                    let current = self.current_session(who)?;
                    let q = self
                        .store
                        .enqueue(update_id, chat, message, &prompt, &session, who.id)?;
                    self.ack_queued(who, chat, Some(message), &q, &session, &current, "")
                        .await?;
                    self.wake.notify_one();
                    format!("✅ Sent to OpenCode:\n\n{prompt}")
                }
            }
            ToolAction::Spawn { prompt, project } => {
                // The card named a project: start there or not at all.
                if self.current_project_name(who).as_deref() != Some(project.as_str()) {
                    format!("That card was for project {project}, which is no longer the current one. Ask again.")
                } else {
                    let dir = self.current_dir(who)?;
                    // Derived from the tap's update, so a redelivered update reuses the session.
                    let session = format!("ses_telegram_spawn_{update_id}");
                    self.create_session_with_id(who, &dir, &session).await?;
                    self.store
                        .enqueue(update_id, chat, message, &prompt, &session, who.id)?;
                    let sent = self
                        .reply(
                            chat,
                            Some(message),
                            "Started a new session for this; it runs alongside the others. \
                             Reply to its answer to follow up there.",
                        )
                        .await;
                    self.store.record_replies(chat, &sent, &session, who.id)?;
                    self.wake.notify_one();
                    format!("✅ Started a new session:\n\n{prompt}")
                }
            }
            ToolAction::Stop { all } => self.stop(who, if all { "all" } else { "" }, None).await?,
            ToolAction::Project { name } => match self.project_inner(who, &name, Self::paths_ok(who, chat)).await {
                Ok(t) => t,
                Err(e) => format!("/project failed: {e:#}"),
            },
        };
        self.edit(who, chat, message, &done, &[], None).await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eight_small_tools_with_short_descriptions() {
        let s = specs(Scope::Private);
        assert_eq!(s.len(), 8);
        // A group gets the one tool, without a project argument.
        let g = specs(Scope::Group);
        assert_eq!(g.len(), 1);
        assert_eq!(g[0]["function"]["name"], "dispatch");
        assert!(
            g[0]["function"]["parameters"]["properties"]
                .as_object()
                .unwrap()
                .is_empty()
        );
        for t in &s {
            assert!(t["function"]["description"].as_str().unwrap().len() < 130);
        }
    }

    #[test]
    fn results_are_clipped_and_control_characters_dropped() {
        assert_eq!(clip("a\u{1b}[31mb\nc"), "a[31mb\nc");
        assert!(clip(&"x".repeat(5000)).ends_with("(cut short)"));
    }

    #[test]
    fn prompts_are_validated() {
        assert!(prompt_arg(&json!({})).is_err());
        assert!(prompt_arg(&json!({"prompt": "  "})).is_err());
        assert!(prompt_arg(&json!({"prompt": "x".repeat(2000)})).is_err());
        // Invisible characters are refused, not stripped, so the card and the queued text stay identical.
        for hidden in [
            "a\u{200b}b",
            "a\u{202e}b",
            "a\u{e0041}b",
            "a\u{feff}b",
            "a\u{ad}b",
            "a\u{2060}b",
        ] {
            assert!(prompt_arg(&json!({"prompt": hidden})).is_err(), "{hidden:?}");
        }
        assert_eq!(
            prompt_arg(&json!({"prompt": format!("first\n{}\nsecond  ", "\n".repeat(1400))})).unwrap(),
            "first\n\nsecond"
        );
        assert_eq!(
            prompt_arg(&json!({"prompt": "héllo 日本語 🎉"})).unwrap(),
            "héllo 日本語 🎉"
        );
        assert_eq!(prompt_arg(&json!({"prompt": " fix it "})).unwrap(), "fix it");
    }
}
