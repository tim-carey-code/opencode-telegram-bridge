//! The morning digest: once a day, at `digest.time`, the owner gets a short summary of what ran since the last one
//! (prompts done and failed, scheduled runs, who sent them) and what is still queued. Owner only, sent to the owner's
//! private chat. The last send time is kept in the database, so a restart neither repeats nor loses a digest;
//! after downtime one digest is sent, covering the whole gap.

use anyhow::Result;
use tracing::warn;

use super::Bridge;
use crate::store::{self, Finished};

const KEY_LAST: &str = "digest_last";
/// When the previous digest was actually sent; the next one starts counting there, so a late send is not counted twice.
const KEY_COVER: &str = "digest_cover";
/// When the last failed attempt was, so a down Telegram is retried every few minutes, not every loop.
const KEY_TRY: &str = "digest_try";
const RETRY_MS: i64 = 5 * 60_000;
const DAY_MS: i64 = 86_400_000;
/// Longest look-back for a digest, so the first one after a long gap stays about a day.
const MAX_LOOKBACK_MS: i64 = 2 * DAY_MS;
/// Errors shown at most.
const MAX_ERRORS: usize = 3;

/// The most recent time at or before `now_ms` that is `minute_utc` minutes into a UTC day.
fn latest_slot(now_ms: i64, minute_utc: u32) -> i64 {
    let today = now_ms - now_ms.rem_euclid(DAY_MS) + i64::from(minute_utc) * 60_000;
    if today <= now_ms { today } else { today - DAY_MS }
}

fn render(rows: &[Finished], waiting: usize, running: usize, name: &dyn Fn(Option<i64>) -> String) -> String {
    let failed: Vec<&Finished> = rows.iter().filter(|r| r.failed).collect();
    let scheduled = rows.iter().filter(|r| r.scheduled).count();
    let mut out = vec![format!(
        "☀️ Morning digest\n{} prompts finished since the last one: {} ok, {} failed. {} were scheduled runs.",
        rows.len(),
        rows.len() - failed.len(),
        failed.len(),
        scheduled
    )];
    let mut people: Vec<(String, usize)> = Vec::new();
    for r in rows {
        let n = name(r.user_id);
        match people.iter_mut().find(|(p, _)| *p == n) {
            Some((_, c)) => *c += 1,
            None => people.push((n, 1)),
        }
    }
    if people.len() > 1 {
        out.push(
            people
                .iter()
                .map(|(p, c)| format!("{p}: {c}"))
                .collect::<Vec<_>>()
                .join(" · "),
        );
    }
    for f in failed.iter().rev().take(MAX_ERRORS) {
        let e = crate::dashboard::scrub(&f.error, "");
        out.push(format!("❌ {}", if e.is_empty() { "failed".to_string() } else { e }));
    }
    out.push(format!("Now: {running} running, {waiting} waiting."));
    out.join("\n")
}

impl Bridge {
    /// Send the digest if its time has come. Called by the worker loop; cheap when nothing is due.
    pub(crate) async fn maybe_send_digest(&self, now_ms: i64) -> Result<()> {
        let Some(minute) = self.cfg.digest_minute_utc else {
            return Ok(());
        };
        let slot = latest_slot(now_ms, minute);
        let last: i64 = self.store.get(KEY_LAST)?.and_then(|v| v.parse().ok()).unwrap_or(0);
        if last >= slot {
            return Ok(());
        }
        // The very first run only starts the clock; nobody wants a digest of the whole database.
        if last == 0 {
            self.store.set(KEY_LAST, &slot.to_string())?;
            self.store.set(KEY_COVER, &now_ms.to_string())?;
            return Ok(());
        }
        let tried: i64 = self.store.get(KEY_TRY)?.and_then(|v| v.parse().ok()).unwrap_or(0);
        if now_ms - tried < RETRY_MS {
            return Ok(());
        }
        // From when the last digest was sent (not when it was due), at most two days back.
        let cover: i64 = self.store.get(KEY_COVER)?.and_then(|v| v.parse().ok()).unwrap_or(last);
        let rows = self.store.finished_since(cover.max(now_ms - MAX_LOOKBACK_MS))?;
        let pending = self.store.pending()?;
        let running = pending.iter().filter(|p| p.state == store::State::Active).count();
        let waiting = pending.len() - running;
        let owner = self.cfg.telegram.allowed_user_id;
        let guests = self.cfg.telegram.guests.clone();
        let name = move |u: Option<i64>| match u {
            None => "you".to_string(),
            Some(id) if id == owner => "you".to_string(),
            Some(id) => guests
                .iter()
                .find(|g| g.id == id)
                .map_or_else(|| id.to_string(), |g| g.name.clone()),
        };
        let text = render(&rows, waiting, running, &name);
        // Marked as sent only once Telegram took it; a failure is tried again in a few minutes.
        match self.tg.send_text(owner, &text, None).await {
            Ok(ids) if !ids.is_empty() => {
                self.store.set(KEY_LAST, &slot.to_string())?;
                self.store.set(KEY_COVER, &now_ms.to_string())?;
            }
            _ => {
                warn!("could not send the morning digest; will try again");
                self.store.set(KEY_TRY, &now_ms.to_string())?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_latest_slot_is_today_or_yesterday() {
        let midnight = 1_796_774_400_000; // a UTC midnight
        let eight = 8 * 60;
        assert_eq!(latest_slot(midnight + 9 * 3_600_000, eight), midnight + 8 * 3_600_000);
        assert_eq!(
            latest_slot(midnight + 3_600_000, eight),
            midnight - DAY_MS + 8 * 3_600_000
        );
        assert_eq!(latest_slot(midnight + 8 * 3_600_000, eight), midnight + 8 * 3_600_000);
    }

    #[test]
    fn summarises_counts_people_and_errors() {
        let row = |user, scheduled, failed, error: &str| Finished {
            user_id: user,
            scheduled,
            failed,
            error: error.into(),
        };
        let rows = [
            row(None, true, false, ""),
            row(Some(5), false, true, "cannot read /srv/p/x: denied"),
            row(None, false, false, ""),
        ];
        let text = render(&rows, 2, 1, &|u| {
            if u == Some(5) { "buddy".into() } else { "you".into() }
        });
        assert!(text.contains("3 prompts") && text.contains("2 ok, 1 failed") && text.contains("1 were scheduled"));
        assert!(text.contains("you: 2 · buddy: 1"), "{text}");
        assert!(text.contains("❌ cannot read <path>: denied"), "{text}");
        assert!(text.contains("Now: 1 running, 2 waiting."));
    }
}
