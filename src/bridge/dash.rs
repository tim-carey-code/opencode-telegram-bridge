//! The status card: `/status`, `/queue` and `/dashboard` are one message with three views (status, queue, dashboard),
//! switched and refreshed in place by its buttons. The dashboard's data and its per-viewer filtering live in
//! [`crate::dashboard`]; every view filters by the person who asked, and only they may tap the card.

use anyhow::Result;
use serde::{Deserialize, Serialize};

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

/// What the status card shows. `/status`, `/queue` and `/dashboard` open it on their own view.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum View {
    #[default]
    Status,
    Queue,
    Dashboard,
}

const VIEWS: [(View, &str); 3] = [
    (View::Status, "Status"),
    (View::Queue, "Queue"),
    (View::Dashboard, "Dashboard"),
];

/// Telegram refuses a message over 4096 characters, and a card is one message, so a view is cut well before that.
const MAX_CARD_CHARS: usize = 3800;

/// Cut `text` to fit one card, at a line break when there is one.
fn fit(text: String) -> String {
    if text.chars().count() <= MAX_CARD_CHARS {
        return text;
    }
    let cut: String = text.chars().take(MAX_CARD_CHARS).collect();
    let cut = match cut.rfind('\n') {
        Some(i) if i > MAX_CARD_CHARS / 2 => &cut[..i],
        _ => &cut[..],
    };
    format!("{cut}\n… (cut: too long for one message)")
}

/// The buttons: a row naming each view (the one shown is marked), then Refresh. `c:d:0` refreshes, `c:d:1..3` pick a
/// view. The dashboard lists sessions and projects, so it is offered only in the private chat.
fn buttons(shown: View, private: bool) -> Vec<Vec<Button>> {
    let tabs = VIEWS
        .iter()
        .enumerate()
        .filter(|(_, (v, _))| private || *v != View::Dashboard)
        .map(|(i, (v, name))| {
            let label = if *v == shown {
                format!("• {name}")
            } else {
                (*name).to_string()
            };
            (label, format!("c:d:{}", i + 1))
        })
        .collect();
    vec![tabs, vec![("🔄 Refresh".to_string(), "c:d:0".to_string())]]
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
        let snapshot = dashboard::collect(&self.store, &self.oc, &self.cfg, &self.viewer(who)?, now_ms).await?;
        Ok(dashboard::render(&snapshot, &clock()))
    }

    /// The text of one view, for the person's own private chat or for a group (where everyone reads it: no folder
    /// paths, no private project names, no session titles or prompt text from other chats, no dashboard).
    async fn view_text(&self, who: &Who, view: View, chat: i64) -> Result<String> {
        let text = match view {
            View::Status => self.status_text(who, chat).await?,
            View::Queue => self.queue_text(who, chat).await?,
            View::Dashboard if Self::private_chat(who, chat) => self.dashboard_text(who).await?,
            View::Dashboard => "The dashboard lists your sessions and projects, so it is shown only in your private \
                                chat with the bot."
                .to_string(),
        };
        Ok(fit(text))
    }

    /// `/status`, `/queue` and `/dashboard`: the card, opened on `view`.
    pub(super) async fn status_card(&self, who: &Who, chat: i64, reply_to: Option<i64>, view: View) -> Result<()> {
        let text = self.view_text(who, view, chat).await?;
        let private = Self::private_chat(who, chat);
        self.send_card(
            who,
            chat,
            reply_to,
            &text,
            &buttons(view, private),
            &Card::Status { view },
        )
        .await;
        Ok(())
    }

    /// A tap on the card: show `view` (or, with `None`, the same one again) as it is now.
    pub(super) async fn show_status_view(
        &self,
        who: &Who,
        chat: i64,
        message: i64,
        shown: View,
        pick: Option<View>,
    ) -> Result<()> {
        let view = pick.unwrap_or(shown);
        let text = self.view_text(who, view, chat).await?;
        let private = Self::private_chat(who, chat);
        self.edit(
            who,
            chat,
            message,
            &text,
            &buttons(view, private),
            Some(&Card::Status { view }),
        )
        .await;
        Ok(())
    }
}

/// The view a `c:d:<n>` tap picks (`0`: refresh the one shown).
pub(super) fn picked_view(n: usize) -> Option<View> {
    n.checked_sub(1).and_then(|i| VIEWS.get(i)).map(|(v, _)| *v)
}
