//! `/dashboard`: one message with sessions, queue and recent errors, edited in place by a Refresh button.
//! The data and its per-viewer filtering live in [`crate::dashboard`].

use anyhow::Result;

use super::cards::Card;
use super::{Bridge, Who};
use crate::dashboard::{self, Viewer};
use crate::store;
use crate::telegram::Button;

fn clock() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    format!("{:02}:{:02}:{:02} UTC", secs / 3600 % 24, secs / 60 % 60, secs % 60)
}

fn refresh_button() -> Vec<Vec<Button>> {
    vec![vec![("🔄 Refresh".to_string(), "c:d:0".to_string())]]
}

impl Bridge {
    fn viewer(&self, who: &Who) -> Result<Viewer> {
        let dir = self.current_dir(who)?;
        let project = match &who.guest {
            Some(g) => g.project.0.clone(),
            None => self
                .cfg
                .opencode
                .projects
                .iter()
                .find(|(_, p)| p.to_string_lossy() == dir)
                .map_or_else(|| dir.clone(), |(n, _)| n.clone()),
        };
        Ok(Viewer {
            user_id: who.id,
            owner: who.is_owner(),
            dir,
            project,
            current_session: self.store.get(&who.key(store::KEY_SESSION))?,
        })
    }

    /// The dashboard text for `who`, as of now.
    pub(super) async fn dashboard_text(&self, who: &Who) -> Result<String> {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64);
        let snapshot = dashboard::collect(&self.store, self.oc(who), &self.cfg, &self.viewer(who)?, now_ms).await?;
        Ok(dashboard::render(&snapshot, &clock()))
    }

    pub(super) async fn dashboard_card(&self, who: &Who, chat: i64, reply_to: Option<i64>) -> Result<()> {
        let text = self.dashboard_text(who).await?;
        self.send_card(who, chat, reply_to, &text, &refresh_button(), &Card::Dashboard)
            .await;
        Ok(())
    }

    /// A Refresh tap: the same message, now showing the current state.
    pub(super) async fn refresh_dashboard(&self, who: &Who, chat: i64, message: i64) -> Result<()> {
        let text = self.dashboard_text(who).await?;
        self.edit(who, chat, message, &text, &refresh_button(), Some(&Card::Dashboard))
            .await;
        Ok(())
    }
}
