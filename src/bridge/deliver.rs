//! Delivering an answer so a restart or a failed send never loses or repeats it.
//!
//! When a turn ends, the final text is saved under the prompt BEFORE anything is sent. Each piece
//! (Telegram caps a message, so long answers are several) is then sent and counted. After a restart an
//! active prompt with a saved answer is not run or waited for again: delivery resumes at the first piece
//! not yet counted. The only repeat possible is the one piece in flight when the process died, since
//! Telegram has no way to send idempotently.

use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tracing::{error, info, warn};

use super::Bridge;
use crate::store::{Prompt, State};
use crate::telegram;

/// A finished turn waiting to be delivered.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Saved {
    pub text: String,
    pub failed: bool,
    pub error: Option<String>,
    pub session: String,
    pub user: i64,
}

fn answer_key(prompt: i64) -> String {
    format!("answer:{prompt}")
}

/// The bot's "Queued" notice messages for a prompt, comma separated.
pub(super) fn ack_key(prompt: i64) -> String {
    format!("ack:{prompt}")
}

fn sent_key(prompt: i64) -> String {
    format!("answer_sent:{prompt}")
}

/// How many times one piece is tried before the prompt is given up on.
const ATTEMPTS: u32 = 4;

/// Pause before retrying a piece (short in tests).
fn retry_pause(attempt: u32) -> Duration {
    if cfg!(test) {
        Duration::from_millis(10)
    } else {
        Duration::from_secs(2 * u64::from(attempt))
    }
}

/// How long a piece keeps being retried while Telegram is unreachable (or failing on its side) before giving up.
const OUTAGE_LIMIT: Duration = Duration::from_secs(6 * 3600);

/// A failure that says nothing about the chat or the message: Telegram or the network is down for the moment.
fn is_outage(e: &telegram::Error) -> bool {
    match e {
        telegram::Error::Transport(_) => true,
        telegram::Error::Api { code, .. } => *code == 429 || *code >= 500,
    }
}

/// Pause between tries during an outage: 5 s, 10 s, ... up to a minute (short in tests).
fn outage_pause(attempt: u32) -> Duration {
    if cfg!(test) {
        Duration::from_millis(10)
    } else {
        Duration::from_secs((5 * u64::from(attempt)).min(60))
    }
}

impl Bridge {
    /// Delete the "Queued" notice of a finished prompt (only the bot's own message; failures are ignored).
    async fn forget_acks(&self, p: &Prompt) {
        let Ok(Some(ids)) = self.store.get(&ack_key(p.id)) else {
            return;
        };
        for id in ids.split(',').filter_map(|i| i.parse::<i64>().ok()) {
            let _ = self.tg.delete_message(p.chat_id, id).await;
        }
        let _ = self.store.delete(&ack_key(p.id));
    }

    /// Keep the finished answer, so delivery can resume after a restart.
    pub(super) fn save_answer(&self, p: &Prompt, saved: &Saved) -> Result<()> {
        self.store.set(&answer_key(p.id), &serde_json::to_string(saved)?)?;
        self.store.set(&sent_key(p.id), "0")?;
        Ok(())
    }

    /// The answer saved for `p` by a previous run that was cut off before finishing delivery.
    pub(super) fn saved_answer(&self, p: &Prompt) -> Option<Saved> {
        serde_json::from_str(&self.store.get(&answer_key(p.id)).ok()??).ok()
    }

    /// Send every piece not yet sent, then finish the prompt. A piece that keeps failing ends the prompt as
    /// failed (the answer is dropped, with the error recorded) so a dead chat can't stall its session.
    pub(super) async fn deliver(&self, p: &Prompt, saved: &Saved) -> Result<()> {
        let chunks = telegram::Client::markdown_chunks(&saved.text);
        let mut done: usize = self
            .store
            .get(&sent_key(p.id))?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
            .min(chunks.len());
        if done > 0 {
            info!(
                prompt = p.id,
                done,
                of = chunks.len(),
                "resuming a partly delivered answer"
            );
        }
        let mut gave_up: Option<String> = None;
        while done < chunks.len() {
            let reply_to = (done == 0).then_some(p.tg_message_id);
            let mut attempt = 0;
            let mut outage_tries = 0;
            let outage_since = std::time::Instant::now();
            let ids = loop {
                attempt += 1;
                match self.tg.send_markdown_chunk(p.chat_id, &chunks[done], reply_to).await {
                    Ok(ids) => break Some(ids),
                    // The answer is saved: wait out an outage rather than throw it away.
                    Err(e) if is_outage(&e) && outage_since.elapsed() < OUTAGE_LIMIT => {
                        outage_tries += 1;
                        attempt = 0;
                        if outage_tries == 1 || outage_tries % 20 == 0 {
                            warn!(
                                prompt = p.id,
                                piece = done,
                                "Telegram is unreachable, will keep retrying: {e}"
                            );
                        }
                        tokio::time::sleep(outage_pause(outage_tries)).await;
                    }
                    Err(e) if attempt < ATTEMPTS => {
                        warn!(
                            prompt = p.id,
                            piece = done,
                            "sending an answer piece failed, retrying: {e}"
                        );
                        tokio::time::sleep(retry_pause(attempt)).await;
                    }
                    Err(e) => {
                        error!(prompt = p.id, piece = done, "giving up on delivering the answer: {e}");
                        gave_up = Some(format!("could not deliver the answer to Telegram: {e}"));
                        break None;
                    }
                }
            };
            let Some(ids) = ids else { break };
            self.store.record_replies(p.chat_id, &ids, &saved.session, saved.user)?;
            done += 1;
            self.store.set(&sent_key(p.id), &done.to_string())?;
        }
        let (state, error) = match (&gave_up, saved.failed) {
            (Some(e), _) => (State::Failed, Some(e.as_str())),
            (None, true) => (State::Failed, saved.error.as_deref()),
            (None, false) => (State::Done, None),
        };
        self.store.finish(p.id, state, error)?;
        self.store.delete(&answer_key(p.id))?;
        self.store.delete(&sent_key(p.id))?;
        self.forget_acks(p).await;
        info!(prompt = p.id, failed = saved.failed, "prompt finished");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outages_are_told_apart_from_refusals() {
        let api = |code| telegram::Error::Api {
            code,
            description: String::new(),
            retry_after: None,
        };
        assert!(is_outage(&telegram::Error::Transport("down".into())));
        assert!(is_outage(&api(502)));
        assert!(is_outage(&api(429)));
        assert!(!is_outage(&api(403)));
        assert!(!is_outage(&api(400)));
    }
}
