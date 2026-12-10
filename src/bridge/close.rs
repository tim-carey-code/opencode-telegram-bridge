//! Closing a session from the `/sessions` card: stop its turn, drop its waiting prompts and archive it.
//! Archiving hides it from lists but keeps its history, so it can still be opened in OpenCode itself.

use anyhow::{Context, Result};
use tracing::{info, warn};

use super::{Bridge, Who};
use crate::store;

impl Bridge {
    /// Close `session` for `who`. Only bridge sessions the person owns can be closed. If it was their
    /// current session, they move to their most recent other session, or a new one.
    pub(super) async fn close_session(&self, who: &Who, session: &str) -> Result<String> {
        let dir = self.current_dir(who)?;
        let mine = self.user_sessions(who, &dir).await?;
        if !mine.iter().any(|s| s.id == session) {
            return Ok("That session no longer exists, or isn't yours. Send /sessions again.".into());
        }
        let label = self.session_label(session).await;
        // Taken after the label read; shared with the worker, so no prompt is handed to the session mid-close.
        let lock = self.session_lock(session);
        let _guard = lock.lock().await;
        let dropped = self.store.cancel_queued_for(session)?;
        let active = self
            .store
            .pending()?
            .iter()
            .any(|p| p.session_id.as_deref() == Some(session) && p.state == store::State::Active);
        if active || self.oc_s(session).is_running(session).await.unwrap_or(false) {
            match self.oc_s(session).interrupt(session).await {
                Ok(_) => {}
                Err(e) => warn!(session, "cannot interrupt before closing: {e}"),
            }
        }
        self.store.forget_replies(session)?;
        // Closing a schedule's session ends the schedule, or its next run would reopen the session.
        if let Some(id) = super::schedule::schedule_id_of(session)
            && self.store.remove_schedule(id, who.id)?
        {
            info!(session, schedule = id, "schedule removed with its closed session");
        }
        self.oc_s(session)
            .archive_session(session)
            .await
            .context("cannot archive the session")?;
        info!(session, user = who.id, dropped, "session closed");
        if self.current_session(who).ok().as_deref() == Some(session) {
            let next = mine.iter().find(|s| s.id != session).map(|s| s.id.clone());
            let next = match next {
                Some(id) => id,
                None => self.create_session(who, &dir).await?,
            };
            self.store.set(&who.key(store::KEY_SESSION), &next)?;
            self.store.set(&who.key(&store::session_key(&dir)), &next)?;
            if let Err(e) = self.apply_model(who, &next, &dir).await {
                warn!("cannot apply the model to {next}: {e:#}");
            }
        }
        let waiting = match dropped {
            0 => String::new(),
            1 => " Its 1 waiting prompt was dropped.".to_string(),
            n => format!(" Its {n} waiting prompts were dropped."),
        };
        Ok(format!(
            "Closed {label}. It is archived, so its history is still in OpenCode.{waiting}"
        ))
    }
}
