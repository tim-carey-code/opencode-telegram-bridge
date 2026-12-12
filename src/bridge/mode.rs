//! `/mode`: switch a session between the read-only `plan` agent (the default for every new session)
//! and `build`. Build needs a confirmation tap, and what it may do depends on the person: the owner gets
//! edits and shell, an admin only what their `build` setting allows (default: no build mode at all).
//!
//! Claude Code evaluates the agent's permission rules first and the session's after them, last match wins.
//! The bridge's plan rules hard-deny `edit` and `shell`, so switching only the agent would leave a
//! `build` session that can't build. A switch therefore changes both, in the order that keeps every
//! in-between state at most as permissive as the two ends:
//! - to build: agent first (build agent, plan rules still deny), then the build rules;
//! - to plan: the plan rules first, then the agent.
//!
//! Before each prompt, [`Bridge::reconcile_mode`] checks the session against what its person may do
//! now, so a narrowed `build` setting or a half-finished switch can't outlive the next prompt.

use anyhow::{Context, Result};
use tracing::{info, warn};

use super::cards::Card;
use super::{Bridge, Who};
use crate::config::{BuildLevel, build_permissions};
use crate::telegram::Button;

/// Claude Code's built-in write-capable agent.
pub(super) const BUILD_AGENT: &str = "build";

const NOT_ALLOWED: &str = "Build mode isn't enabled for you, so your sessions stay in read-only plan mode. \
The bot's owner can turn it on.";

impl Who {
    /// What build mode may do for this person. The owner always gets everything.
    pub fn build_level(&self) -> BuildLevel {
        self.guest.as_ref().map_or(BuildLevel::Full, |g| g.build)
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

impl Bridge {
    /// The session rules for build mode for this person: their level, plus the extra folders the config gives them.
    pub(super) fn build_rules(&self, who: &Who, level: BuildLevel) -> Vec<crate::opencode::PermissionRule> {
        build_permissions(level, self.extra_dirs(who))
    }

    /// The folders outside the project that `who`'s build sessions may use (`external_dirs`).
    pub(super) fn extra_dirs<'a>(&'a self, who: &'a Who) -> &'a [std::path::PathBuf] {
        match &who.guest {
            Some(g) => &g.external_dirs,
            None => &self.cfg.opencode.external_dirs,
        }
    }

    /// Whether a new session of this person starts in build mode (the config says so, and they may build).
    pub(super) fn starts_in_build(&self, who: &Who) -> bool {
        let wanted = match &who.guest {
            Some(g) => g.start_in_build,
            None => self.cfg.opencode.owner_starts_in_build,
        };
        wanted && who.build_level() != BuildLevel::None
    }
}

/// A line added to prompts in build sessions that may use folders outside the project, naming them. Without it the
/// agent can't know them and may, say, put a git worktree next to the project, where every call is then refused.
pub(super) fn folders_note(dirs: &[std::path::PathBuf]) -> String {
    if dirs.is_empty() {
        return String::new();
    }
    let list: Vec<String> = dirs.iter().map(|d| d.display().to_string()).collect();
    format!(
        "\n\n[Note from the Telegram bridge: besides the project folder, you may only read and write inside these \
         folders: {}. Put any new git worktree inside one of them (for example {}/<branch-name>); anywhere else is blocked.]",
        list.join(", "),
        list[0]
    )
}

/// Whether a plan-mode answer asks to switch to a write-capable agent.
pub(super) fn asks_for_build(reply: &str) -> bool {
    let text = reply.to_lowercase();
    [
        "build agent",
        "build mode",
        "switch to build",
        "switch to a build",
        "switch to the build",
        "switch agents",
        "switch agent",
        "switch modes",
    ]
    .iter()
    .any(|p| text.contains(p))
}

pub(super) const BUILD_HINT: &str = "_Reply /mode to this answer to switch its session to build._";

fn mode_name(build: bool) -> &'static str {
    if build { "🔨 build" } else { "📝 plan (read-only)" }
}

fn buttons(build: bool) -> Vec<Vec<Button>> {
    let mark = |on: bool| if on { "✅ " } else { "" };
    vec![vec![
        (format!("{}📝 Plan", mark(!build)), "c:o:0".into()),
        (format!("{}🔨 Build", mark(build)), "c:o:1".into()),
    ]]
}

impl Bridge {
    /// Whether the session runs the build agent now.
    pub(super) async fn is_build(&self, session: &str) -> Result<bool> {
        let info = self.oc.get_session(session).await?;
        Ok(info.agent.as_deref() == Some(BUILD_AGENT))
    }

    /// Whether a prompt would run in build mode right now: the same decision as [`Self::reconcile_mode`] makes before
    /// every prompt, without changing anything (a build agent without the right rules runs in plan).
    fn would_build(&self, who: &Who, session: &str, info: &crate::opencode::SessionInfo) -> bool {
        let level = if session.starts_with(super::schedule::SCHEDULE_SESSION_PREFIX) {
            BuildLevel::None
        } else {
            who.build_level()
        };
        if info.agent.as_deref() != Some(BUILD_AGENT) || level == BuildLevel::None {
            return false;
        }
        info.permissions.as_ref() == Some(&self.build_rules(who, level))
            || (self.starts_in_build(who)
                && info.permissions.is_some()
                && info.permissions.as_ref() != Some(&self.cfg.opencode.permissions))
    }

    /// Whether the last "where am I" read timed out a moment ago, so Claude Code is probably hung.
    pub(super) fn place_is_slow(&self) -> bool {
        self.place_slow_until.load(std::sync::atomic::Ordering::Relaxed) > now_ms()
    }

    /// The "where am I" line for a session, names only (never a folder): `📁 project · 🔨 build · 🧵 “title”`.
    /// The project is left out for an admin, who has just the one. In a group (`chat < 0`, where others read it)
    /// the title is left out, and the project is named only for the project that group is tied to, since the
    /// session may be one the owner started in private. One Claude Code read with a short cap; after a timeout no
    /// read is made for 30 seconds, so a hung Claude Code can't hold up the poll loop on every message. Empty when
    /// Claude Code can't answer, and callers then leave the line out.
    pub(super) async fn place_line(&self, who: &Who, chat: i64, session: &str, with_title: bool) -> String {
        if self.place_is_slow() {
            return String::new();
        }
        let info = match tokio::time::timeout(std::time::Duration::from_secs(2), self.oc.get_session(session)).await {
            Ok(Ok(info)) => info,
            Ok(Err(_)) => return String::new(),
            Err(_) => {
                self.place_slow_until
                    .store(now_ms() + 30_000, std::sync::atomic::Ordering::Relaxed);
                return String::new();
            }
        };
        let group = chat < 0;
        let mut parts = Vec::new();
        if who.is_owner()
            && let Some(loc) = &info.location
        {
            let tied = self
                .cfg
                .telegram
                .group_projects
                .iter()
                .any(|(id, _, d)| *id == chat && d.to_string_lossy() == loc.directory);
            if !group || tied {
                parts.push(format!(
                    "📁 {}",
                    super::commands::safe_text(&self.project_name_of(&loc.directory))
                ));
            }
        }
        parts.push(if self.would_build(who, session, &info) {
            "🔨 build".to_string()
        } else {
            "📝 plan".to_string()
        });
        if with_title && !group {
            let title = match info.title.as_deref().map(str::trim) {
                Some(t) if !t.is_empty() => format!("\u{201c}{}\u{201d}", super::commands::title_text(t)),
                _ => "a new session".into(),
            };
            parts.push(format!("🧵 {title}"));
        }
        parts.join(" · ")
    }

    /// The `/status` line for the session's mode.
    pub(super) async fn mode_line(&self, who: &Who, session: &str) -> String {
        match self.is_build(session).await {
            Ok(true) => format!("Mode: 🔨 build ({}).", who.build_level().describe()),
            Ok(false) => "Mode: 📝 plan (read-only).".into(),
            Err(e) => {
                warn!("cannot read the session's agent: {e:#}");
                "Mode: unknown (Claude Code is unreachable).".into()
            }
        }
    }

    /// `/mode`, `/mode plan`, `/mode build`.
    pub(super) async fn mode_cmd(
        &self,
        who: &Who,
        chat: i64,
        reply_to: Option<i64>,
        arg: &str,
        picked: Option<String>,
    ) -> Result<()> {
        let session = match picked {
            Some(s) if self.may_switch(who, &s).await => s,
            Some(_) => {
                self.reply_only(
                    chat,
                    reply_to,
                    "That message's session isn't one of yours in this project.",
                )
                .await;
                return Ok(());
            }
            None => self.current_session(who)?,
        };
        match arg.trim().to_lowercase().as_str() {
            "" => {
                if who.build_level() == BuildLevel::None {
                    self.reply_only(chat, reply_to, NOT_ALLOWED).await;
                    return Ok(());
                }
                let build = self.is_build(&session).await?;
                let label = self.session_label(&session).await;
                let text = format!("{label} is in {} mode.\n\nTap to switch:", mode_name(build));
                self.send_card(who, chat, reply_to, &text, &buttons(build), &Card::Mode { session })
                    .await;
            }
            "plan" => {
                let text = self.switch_mode(who, &session, false).await?;
                self.reply_only(chat, reply_to, &text).await;
            }
            "build" => {
                if who.build_level() == BuildLevel::None {
                    self.reply_only(chat, reply_to, NOT_ALLOWED).await;
                    return Ok(());
                }
                let (text, rows) = self.confirm_card(who, &session).await;
                let card = Card::Confirm {
                    action: super::cards::ConfirmAction::Build { session },
                };
                self.send_card(who, chat, reply_to, &text, &rows, &card).await;
            }
            _ => {
                self.reply_only(chat, reply_to, "Usage: /mode, /mode plan or /mode build")
                    .await
            }
        }
        Ok(())
    }

    /// The confirmation asked before build mode goes on.
    pub(super) async fn confirm_card(&self, who: &Who, session: &str) -> (String, Vec<Vec<Button>>) {
        let label = self.session_label(session).await;
        let what = match who.build_level() {
            BuildLevel::Full => "create and edit files in the project folder and run shell commands. \
                Shell commands run as the Claude Code service's user, so they are not limited to the folder."
                .to_string(),
            level => format!(
                "make {}. Config and dot folders such as .opencode and .git stay locked.",
                level.describe()
            ),
        };
        let issue = if self
            .store
            .get(&super::issue::issue_key(session))
            .ok()
            .flatten()
            .is_some()
        {
            "\n\n⚠️ This session was started from a GitHub issue. Its text was written by whoever filed it, and in build mode \
             the agent can act on it. Read the issue first, or start a fresh session for the build."
        } else {
            ""
        };
        let text = format!(
            "Switch {label} to build mode?\n\nThe agent will be able to {what} /mode plan switches back.{issue}"
        );
        (text, super::cards::confirm_rows("✅ Yes, build"))
    }

    /// Switch `session` to build or plan. Refused while it runs a turn, so a turn never changes mode midway.
    pub(super) async fn switch_mode(&self, who: &Who, session: &str, build: bool) -> Result<String> {
        let level = who.build_level();
        if build && session.starts_with(super::schedule::SCHEDULE_SESSION_PREFIX) {
            return Ok("This is a schedule's session, which always stays read-only.".into());
        }
        if build && level == BuildLevel::None {
            return Ok(NOT_ALLOWED.into());
        }
        // Serialised with the worker handing a prompt to this session (see `process`).
        let lock = self.session_lock(session);
        let _guard = lock.lock().await;
        let running = self
            .store
            .pending()?
            .iter()
            .any(|p| p.session_id.as_deref() == Some(session) && p.state == crate::store::State::Active);
        if running || self.oc.is_running(session).await? {
            return Ok("This session is running a turn. Wait for it to finish (or /stop it), then switch.".into());
        }
        let label = self.session_label(session).await;
        if build {
            let dir = self.current_dir(who)?;
            let agents = self
                .oc
                .list_agents(&dir)
                .await
                .context("cannot list Claude Code agents")?;
            if !agents.iter().any(|a| a.id == BUILD_AGENT) {
                anyhow::bail!("Claude Code has no {BUILD_AGENT:?} agent in this project");
            }
            self.oc
                .set_agent(session, BUILD_AGENT)
                .await
                .context("cannot switch the agent")?;
            self.oc
                .set_permissions(session, &self.build_rules(who, level))
                .await
                .context("cannot set build permissions")?;
            info!(session, user = who.id, ?level, "session switched to build");
            Ok(format!(
                "🔨 {label} is in build mode: {}. Send /mode plan to go back to read-only.",
                level.describe()
            ))
        } else {
            self.to_plan(session).await?;
            info!(session, user = who.id, "session switched to plan");
            Ok(format!("📝 {label} is in plan mode (read-only)."))
        }
    }

    async fn to_plan(&self, session: &str) -> Result<()> {
        // Agent first: if the second call fails, a plan agent with build rules is reset to plan by
        // `reconcile_mode`, whereas a build agent with the plan rules could be read as a trusted build session.
        let o = &self.cfg.opencode;
        self.oc
            .set_agent(session, &o.agent)
            .await
            .context("cannot switch the agent back")?;
        self.oc
            .set_permissions(session, &o.permissions)
            .await
            .context("cannot restore the read-only rules")?;
        Ok(())
    }

    /// Before a prompt runs: make the session's agent and rules agree with each other and with what `who`
    /// may do now. Any doubt resolves to plan: a session is only left in build when its agent is build AND its
    /// rules are exactly the build rules for this person's level, or the person starts in build and the session is on
    /// the build agent with older rules that aren't the plan rules (it then gets exactly their current build rules).
    /// Returns whether it is in build mode.
    pub(super) async fn reconcile_mode(&self, who: &Who, session: &str) -> Result<bool> {
        let info = self.oc.get_session(session).await?;
        // A schedule's session never builds, whatever its person may do.
        let level = if session.starts_with(super::schedule::SCHEDULE_SESSION_PREFIX) {
            BuildLevel::None
        } else {
            who.build_level()
        };
        let build_rules = self.build_rules(who, level);
        let plan_rules = &self.cfg.opencode.permissions;
        let agent_is_build = info.agent.as_deref() == Some(BUILD_AGENT);
        if agent_is_build && level != BuildLevel::None && info.permissions.as_ref() == Some(&build_rules) {
            return Ok(true);
        }
        // Someone configured to start in build (their settings changed since the session began, say a new
        // folder): give the session their current build rules rather than dropping it to plan, because they may
        // never use /mode. Only ever the exact rules their configuration grants now, and never for a session that
        // has the plan rules (a `/mode plan` cut short, or the agent switched outside the bridge): that goes to plan.
        if agent_is_build
            && level != BuildLevel::None
            && self.starts_in_build(who)
            && info.permissions.is_some()
            && info.permissions.as_ref() != Some(plan_rules)
        {
            info!(
                session,
                user = who.id,
                "build session with old rules; applying the current build rules"
            );
            self.oc
                .set_permissions(session, &build_rules)
                .await
                .context("cannot set the session's permission rules")?;
            return Ok(true);
        }
        if agent_is_build {
            warn!(
                session,
                user = who.id,
                "build agent without matching build rules; returning the session to plan"
            );
            self.to_plan(session).await?;
        } else if info.permissions.as_ref() != Some(plan_rules) {
            info!(
                session,
                "plan session has other rules than the plan rules; resetting them"
            );
            self.oc
                .set_permissions(session, plan_rules)
                .await
                .context("cannot set the session's permission rules")?;
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_folders_note_names_every_extra_folder_and_is_empty_without_any() {
        assert_eq!(folders_note(&[]), "");
        let n = folders_note(&["/w/feature".into(), "/w/fix".into()]);
        assert!(
            n.contains("/w/feature, /w/fix") && n.contains("/w/feature/<branch-name>"),
            "{n}"
        );
    }

    #[test]
    fn hint_only_when_the_answer_asks_to_switch() {
        assert!(asks_for_build(
            "To go ahead, switch to a build agent and I'll start with step 1."
        ));
        assert!(asks_for_build("You'll need to Switch Agents first."));
        assert!(!asks_for_build("Here is the plan: 1. read the code 2. fix the bug."));
    }
}
