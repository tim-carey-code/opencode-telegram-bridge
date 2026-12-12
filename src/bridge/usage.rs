//! `/usage`: tokens and cost per person and model, from Claude Code's own message data. The owner sees everyone's
//! sessions in every configured project; an admin only their own sessions in their project.

use anyhow::Result;

use super::{Bridge, Who};
use crate::usage::{self, Row};

impl Bridge {
    /// `private`: the request came in a private chat; per-person lines are only shown there, never in a shared group.
    pub(super) async fn usage_text(&self, who: &Who, private: bool) -> Result<String> {
        let now = crate::store::now_ms();
        let since = (usage::day_start(now) - 6 * usage::DAY_MS) as f64;
        let o = &self.cfg.opencode;
        // Folders to look in: every project for the owner, the admin's own project for an admin.
        let mut dirs: Vec<String> = match &who.guest {
            Some(g) => vec![g.project.1.to_string_lossy().into_owned()],
            None => std::iter::once(&o.project_dir)
                .chain(o.projects.iter().map(|(_, d)| d))
                .map(|d| d.to_string_lossy().into_owned())
                .collect(),
        };
        dirs.sort();
        dirs.dedup();
        let mut rows: Vec<Row> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for dir in &dirs {
            for archived in [false, true] {
                for s in self.oc.list_sessions_where(dir, archived).await? {
                    if s.time.updated < since
                        || !(who.is_owner() || who.owns(s.telegram_user()))
                        || !seen.insert(s.id.clone())
                    {
                        continue;
                    }
                    let user = s.telegram_user().unwrap_or(self.cfg.telegram.allowed_user_id);
                    for m in self.oc.messages_since(&s.id, since).await? {
                        let (Some(t), Some(model)) = (&m.time, &m.model) else {
                            continue;
                        };
                        let tokens = m.tokens.unwrap_or_default();
                        rows.push(Row {
                            user,
                            model: format!("{}/{}", model.provider_id, model.id),
                            at_ms: t.created as i64,
                            cost: m.cost.unwrap_or(0.0),
                            input: tokens.input,
                            output: tokens.output + tokens.reasoning,
                            cache: tokens.cache.read + tokens.cache.write,
                        });
                    }
                }
            }
        }
        let guests = self.cfg.telegram.guests.clone();
        let owner = self.cfg.telegram.allowed_user_id;
        let name = move |u: i64| {
            if u == owner {
                "you".to_string()
            } else {
                guests
                    .iter()
                    .find(|g| g.id == u)
                    .map_or_else(|| format!("user {u}"), |g| g.name.clone())
            }
        };
        Ok(usage::render(&rows, now, who.is_owner() && private, &name))
    }
}
