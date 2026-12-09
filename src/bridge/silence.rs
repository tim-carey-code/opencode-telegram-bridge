//! A silence alert: when a running turn has shown no sign of progress for a while (no new message, no
//! new text, no tool starting or finishing), say so once and name `/stop`. Long tools legitimately go quiet,
//! so the alert is advice, not an action: nothing is interrupted.

use std::time::{Duration, Instant};

use crate::opencode::Message;

/// What the caller should do after an observation.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Step {
    Nothing,
    /// No progress for this long: send the alert (once per stall).
    Alert(Duration),
    /// Progress resumed after an alert: remove it.
    Resumed,
}

pub(super) struct Silence {
    limit: Option<Duration>,
    fingerprint: u64,
    changed_at: Instant,
    alerted: bool,
}

/// A cheap fingerprint of everything after the prompt: it changes whenever text streams in, a tool starts
/// or ends, or a message is added.
pub(super) fn fingerprint(after: &[Message]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    after.len().hash(&mut h);
    for m in after {
        m.id.hash(&mut h);
        m.kind.hash(&mut h);
        m.outcome.hash(&mut h);
        // Length plus the tool states, not the text itself: enough to see change, cheap to compute.
        for part in &m.content {
            part.to_string().len().hash(&mut h);
            if let Some(status) = part.get("state").and_then(|s| s.get("status")).and_then(|s| s.as_str()) {
                status.hash(&mut h);
            }
        }
    }
    h.finish()
}

impl Silence {
    pub fn new(limit: Option<Duration>, now: Instant) -> Self {
        Silence {
            limit,
            fingerprint: 0,
            changed_at: now,
            alerted: false,
        }
    }

    pub fn observe(&mut self, fingerprint: u64, now: Instant) -> Step {
        let Some(limit) = self.limit else { return Step::Nothing };
        if fingerprint != self.fingerprint {
            self.fingerprint = fingerprint;
            self.changed_at = now;
            return if std::mem::take(&mut self.alerted) {
                Step::Resumed
            } else {
                Step::Nothing
            };
        }
        let quiet = now.duration_since(self.changed_at);
        if !self.alerted && quiet >= limit {
            self.alerted = true;
            return Step::Alert(quiet);
        }
        Step::Nothing
    }

    #[cfg(test)]
    pub fn alerted(&self) -> bool {
        self.alerted
    }
}

/// `owner`: the owner gets the command to stop it; an admin doesn't use commands.
pub(super) fn alert_text(quiet: Duration, owner: bool) -> String {
    let minutes = (quiet.as_secs() / 60).max(1);
    if owner {
        format!(
            "⚠️ No progress for {minutes} minutes. It may be on a slow step or stuck. /stop interrupts it; the queue goes on after."
        )
    } else {
        format!(
            "⚠️ No progress for {minutes} minutes. It may be on a slow step or stuck. Say \"stop\" to interrupt it."
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alerts_once_per_stall_and_clears_when_progress_resumes() {
        let t0 = Instant::now();
        let min = |n: u64| t0 + Duration::from_secs(60 * n);
        let mut s = Silence::new(Some(Duration::from_secs(300)), t0);
        assert_eq!(s.observe(1, min(0)), Step::Nothing, "first sight is progress");
        assert_eq!(s.observe(1, min(4)), Step::Nothing);
        assert_eq!(s.observe(1, min(5)), Step::Alert(Duration::from_secs(300)));
        assert!(s.alerted());
        assert_eq!(s.observe(1, min(9)), Step::Nothing, "not again for the same stall");
        assert_eq!(s.observe(2, min(10)), Step::Resumed);
        assert!(!s.alerted());
        assert_eq!(s.observe(2, min(14)), Step::Nothing);
        assert_eq!(
            s.observe(2, min(15)),
            Step::Alert(Duration::from_secs(300)),
            "a new stall alerts again"
        );
    }

    #[test]
    fn off_means_never() {
        let t0 = Instant::now();
        let mut s = Silence::new(None, t0);
        assert_eq!(s.observe(1, t0), Step::Nothing);
        assert_eq!(s.observe(1, t0 + Duration::from_secs(99_999)), Step::Nothing);
    }

    #[test]
    fn fingerprint_changes_with_streaming_text_and_tool_state() {
        let msg = |v: serde_json::Value| -> Message { serde_json::from_value(v).unwrap() };
        let a = msg(
            serde_json::json!({"id": "m1", "type": "assistant", "time": {"created": 1},
            "content": [{"type": "text", "text": "hel"}]}),
        );
        let b = msg(
            serde_json::json!({"id": "m1", "type": "assistant", "time": {"created": 1},
            "content": [{"type": "text", "text": "hello"}]}),
        );
        assert_ne!(fingerprint(&[a]), fingerprint(&[b]));
        let running = msg(
            serde_json::json!({"id": "m1", "type": "assistant", "time": {"created": 1},
            "content": [{"type": "tool", "name": "x", "state": {"status": "running", "input": {}}}]}),
        );
        let done = msg(
            serde_json::json!({"id": "m1", "type": "assistant", "time": {"created": 1},
            "content": [{"type": "tool", "name": "x", "state": {"status": "complete", "input": {}}}]}),
        );
        assert_ne!(fingerprint(&[running]), fingerprint(&[done]));
    }
}
