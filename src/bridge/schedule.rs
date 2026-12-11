//! `/schedule`, `/schedules` and `/unschedule`: prompts that run later or repeatedly.
//!
//! Owner only. Every schedule runs in a session of its own whose ID starts with
//! [`SCHEDULE_SESSION_PREFIX`]; such sessions are always plan (read-only): `/mode` refuses them and
//! `reconcile_mode` returns any that were switched. A run is queued like any other prompt, so it
//! respects `max_parallel` and the per-session order, and is skipped if the previous run of the same
//! schedule is still waiting or running. After downtime a due schedule runs once, not once per missed slot.

use anyhow::Result;
use tracing::{info, warn};

use super::{Bridge, NewPrompt, Who};
use crate::schedule::{self, format_utc};
use crate::store::NewSchedule;

/// Sessions with this ID prefix belong to a schedule and never leave plan mode.
pub(super) const SCHEDULE_SESSION_PREFIX: &str = "ses_telegram_sched_";

/// Most schedules the owner can keep.
const MAX_SCHEDULES: usize = 10;

/// The schedule's session ID. The creation time keeps a database that was reset (so IDs start again at 1)
/// from picking up an old schedule's session.
fn session_of(s: &crate::store::Schedule) -> String {
    format!("{SCHEDULE_SESSION_PREFIX}{}_{}", s.id, s.created_at)
}

/// The schedule number inside a schedule session's ID.
pub(super) fn schedule_id_of(session: &str) -> Option<i64> {
    session
        .strip_prefix(SCHEDULE_SESSION_PREFIX)?
        .split('_')
        .next()?
        .parse()
        .ok()
}

fn describe(kind: &str, interval_secs: i64, next_run: i64) -> String {
    let when = match kind {
        "once" => "once".to_string(),
        "daily" => "daily".to_string(),
        _ => {
            let secs = interval_secs;
            if secs % 86_400 == 0 {
                format!("every {}d", secs / 86_400)
            } else if secs % 3600 == 0 {
                format!("every {}h", secs / 3600)
            } else {
                format!("every {}m", secs / 60)
            }
        }
    };
    format!("{when}, next {}", format_utc(next_run))
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

impl Bridge {
    pub(super) fn schedule_cmd(&self, who: &Who, chat: i64, message_id: i64, args: &str) -> Result<String> {
        let now = now_ms();
        let parsed = match schedule::parse(args, now) {
            Ok(p) => p,
            Err(e) => return Ok(e),
        };
        if self.store.schedules(who.id)?.len() >= MAX_SCHEDULES {
            return Ok(format!(
                "You already have {MAX_SCHEDULES} schedules. /unschedule one first."
            ));
        }
        let dir = self.current_dir(who)?;
        let id = self.store.add_schedule(&NewSchedule {
            user_id: who.id,
            chat_id: chat,
            tg_message_id: message_id,
            dir: &dir,
            kind: parsed.kind,
            interval_secs: parsed.interval_secs,
            prompt: parsed.prompt,
            next_run: parsed.first_run,
        })?;
        self.wake.notify_one();
        info!(schedule = id, kind = parsed.kind, "schedule added");
        Ok(format!(
            "Scheduled #{id}: {}.\nIt runs in its own read-only plan session in this project and replies here. \
             /schedules lists them, /unschedule {id} removes it.",
            describe(parsed.kind, parsed.interval_secs, parsed.first_run)
        ))
    }

    pub(super) fn schedules_text(&self, who: &Who) -> Result<String> {
        let list = self.store.schedules(who.id)?;
        if list.is_empty() {
            return Ok("No schedules. Try /schedule daily 09:00 <prompt> (times are UTC).".into());
        }
        let mut out = vec!["Schedules (UTC):".to_string()];
        for s in &list {
            let prompt: String = s.prompt.chars().take(60).collect();
            out.push(format!(
                "#{} · {} · {} run{}\n   {prompt}",
                s.id,
                describe(&s.kind, s.interval_secs, s.next_run),
                s.runs,
                if s.runs == 1 { "" } else { "s" }
            ));
        }
        out.push("\n/unschedule <number> removes one.".into());
        Ok(out.join("\n"))
    }

    pub(super) fn unschedule(&self, who: &Who, arg: &str) -> Result<String> {
        let Some(id) = arg.trim().trim_start_matches('#').parse::<i64>().ok() else {
            return Ok("Usage: /unschedule <number> (see /schedules)".into());
        };
        Ok(if self.store.remove_schedule(id, who.id)? {
            format!("Removed schedule #{id}. Its session and history are kept.")
        } else {
            format!("There is no schedule #{id}. See /schedules.")
        })
    }

    /// Queue a run for every schedule that is due at `now`. Called by the worker about every 30 seconds.
    pub(crate) async fn run_due_schedules(&self, now: i64) -> Result<()> {
        for s in self.store.due_schedules(now)? {
            // Only the owner can have schedules; a person who lost the right gets theirs ignored.
            let Some(who) = self.who(s.user_id).filter(Who::is_owner) else {
                warn!(
                    schedule = s.id,
                    "dropping a schedule whose owner is no longer the owner"
                );
                self.store.remove_schedule(s.id, s.user_id)?;
                continue;
            };
            // A schedule created in a chat that is no longer allowed must not keep posting there.
            let t = &self.cfg.telegram;
            if s.chat_id != t.allowed_user_id && !t.allowed_chat_ids.contains(&s.chat_id) {
                warn!(schedule = s.id, "dropping a schedule whose chat is no longer allowed");
                self.store.remove_schedule(s.id, s.user_id)?;
                continue;
            }
            let session = session_of(&s);
            let next = schedule::next_run(&s.kind, s.interval_secs, s.next_run, now);
            // The previous run is still going: skip this slot instead of piling up.
            if self
                .store
                .pending()?
                .iter()
                // Only earlier scheduled runs count (negative update IDs), not a reply someone sent into the session.
                .any(|p| p.session_id.as_deref() == Some(session.as_str()) && p.update_id < 0)
            {
                info!(schedule = s.id, "previous run still pending; skipping this one");
                self.store.schedule_ran(s.id, next.or(Some(now + 60_000)))?;
                continue;
            }
            if let Err(e) = self.create_plan_session_with_id(&who, &s.dir, &session).await {
                warn!(
                    schedule = s.id,
                    "cannot create the schedule's session, will retry: {e:#}"
                );
                continue;
            }
            // A stable negative update ID makes a run idempotent if we crash before recording it.
            let update_id = -((s.id << 20) | (s.runs + 1));
            self.queue_prompt(NewPrompt::text(
                update_id,
                s.chat_id,
                s.tg_message_id,
                &s.prompt,
                &session,
                s.user_id,
            ))?;
            self.store.schedule_ran(s.id, next)?;
            info!(schedule = s.id, run = s.runs + 1, "scheduled prompt queued");
            self.wake.notify_one();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule_ids_come_out_of_session_ids() {
        assert_eq!(schedule_id_of("ses_telegram_sched_12_1796788800000"), Some(12));
        assert_eq!(schedule_id_of("ses_other"), None);
    }
}
