//! A live progress message for a running turn: one plain message, sent once the turn has run for a few
//! seconds and edited as tools run, deleted when the answer is ready. It shows tool names and a short
//! file name or pattern, never a command line, file contents or an absolute path.

use std::time::{Duration, Instant};

use serde_json::Value;
use tracing::debug;

use crate::opencode::Message;
use crate::telegram;

/// Fewest seconds between two edits (Telegram rate-limits edits to one chat).
const EDIT_EVERY: Duration = Duration::from_secs(4);

/// What the assistant has done since the prompt.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Summary {
    pub tools: usize,
    /// The newest tool, as "name target".
    pub last_tool: Option<String>,
    pub tool_running: bool,
    pub writing: bool,
}

/// A short, safe description of a tool call's target: the file name or search pattern, trimmed.
fn target(input: &Value) -> Option<String> {
    for key in ["path", "filePath", "file", "pattern", "query", "url"] {
        if let Some(v) = input.get(key).and_then(Value::as_str) {
            let v = if key.to_lowercase().contains("path") || key == "file" {
                v.rsplit(['/', '\\']).next().unwrap_or(v)
            } else {
                v
            };
            let v: String = v.chars().take(40).collect();
            if !v.trim().is_empty() {
                return Some(v);
            }
        }
    }
    None
}

pub(super) fn summarize(after: &[Message]) -> Summary {
    let mut s = Summary::default();
    for m in after.iter().filter(|m| m.kind == "assistant") {
        for part in &m.content {
            match part.get("type").and_then(Value::as_str) {
                Some("tool") => {
                    s.tools += 1;
                    let name = part.get("name").and_then(Value::as_str).unwrap_or("tool");
                    let state = part.get("state");
                    let input = state.and_then(|st| st.get("input")).unwrap_or(&Value::Null);
                    s.last_tool = Some(match target(input) {
                        Some(t) => format!("{name} {t}"),
                        None => name.to_string(),
                    });
                    let status = state.and_then(|st| st.get("status")).and_then(Value::as_str);
                    s.tool_running = matches!(status, Some("running") | Some("streaming"));
                    s.writing = false;
                }
                Some("text") => s.writing = true,
                _ => {}
            }
        }
    }
    s
}

fn render(s: &Summary, elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    let time = if secs >= 60 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    };
    let mut text = format!("⏳ Working… {time}");
    match (&s.last_tool, s.tool_running, s.writing) {
        (Some(t), true, _) => text.push_str(&format!("\n🔧 {t}")),
        (_, _, true) => text.push_str("\n✍️ writing the answer"),
        (Some(t), false, false) => text.push_str(&format!("\n🔧 {t} (done), thinking")),
        _ => text.push_str("\n💭 thinking"),
    }
    if s.tools > 0 {
        text.push_str(&format!(
            "\n{} tool call{} so far",
            s.tools,
            if s.tools == 1 { "" } else { "s" }
        ));
    }
    text
}

/// The progress message of one running prompt.
pub(super) struct Progress {
    started: Instant,
    after: Option<Duration>,
    chat: i64,
    reply_to: i64,
    message: Option<i64>,
    shown: String,
    last_edit: Instant,
}

impl Progress {
    /// `after` is how long to wait before showing anything; `None` turns progress off.
    pub fn new(after: Option<Duration>, chat: i64, reply_to: i64) -> Self {
        Progress {
            started: Instant::now(),
            after,
            chat,
            reply_to,
            message: None,
            shown: String::new(),
            last_edit: Instant::now(),
        }
    }

    /// Show the newest state, creating the message the first time it is due and editing it at most every few seconds.
    pub async fn update(&mut self, tg: &telegram::Client, after_messages: &[Message]) {
        let Some(wait) = self.after else { return };
        let elapsed = self.started.elapsed();
        if elapsed < wait {
            return;
        }
        let text = render(&summarize(after_messages), elapsed);
        match self.message {
            None => match tg.send_plain(self.chat, &text, Some(self.reply_to)).await {
                Ok(id) => {
                    self.message = Some(id);
                    self.shown = text;
                    self.last_edit = Instant::now();
                }
                Err(e) => {
                    debug!("cannot send the progress message: {e}");
                    // Don't retry every second; one failure turns progress off for this prompt.
                    self.after = None;
                }
            },
            Some(id) => {
                // The clock line changes every second, so compare without it.
                let body = |t: &str| t.split_once('\n').map(|(_, rest)| rest.to_string()).unwrap_or_default();
                if self.last_edit.elapsed() >= EDIT_EVERY && body(&text) != body(&self.shown) {
                    if let Err(e) = tg.edit_card(self.chat, id, &text, &[]).await {
                        debug!("cannot edit the progress message: {e}");
                    }
                    self.shown = text;
                    self.last_edit = Instant::now();
                }
            }
        }
    }

    /// The answer is ready (or the turn failed): remove the progress message.
    pub async fn finish(&mut self, tg: &telegram::Client) {
        if let Some(id) = self.message.take()
            && let Err(e) = tg.delete_message(self.chat, id).await
        {
            debug!("cannot delete the progress message: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn msg(v: Value) -> Message {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn summary_names_the_newest_tool_by_file_name_only() {
        let after = [msg(
            json!({"id": "msg_1", "type": "assistant", "time": {"created": 1}, "content": [
                {"type": "tool", "id": "t1", "name": "read", "state": {"status": "completed", "input": {"path": "/etc/shadow-ish/secret.txt"}, "content": []}},
                {"type": "tool", "id": "t2", "name": "grep", "state": {"status": "running", "input": {"pattern": "TODO"}, "metadata": {}}}
            ]}),
        )];
        let s = summarize(&after);
        assert_eq!(s.tools, 2);
        assert_eq!(s.last_tool.as_deref(), Some("grep TODO"));
        assert!(s.tool_running);
        let text = render(&s, Duration::from_secs(75));
        assert!(text.contains("1m 15s") && text.contains("🔧 grep TODO") && text.contains("2 tool calls"));
        let read = summarize(&[msg(
            json!({"id": "msg_1", "type": "assistant", "time": {"created": 1}, "content": [
                {"type": "tool", "id": "t1", "name": "read", "state": {"status": "completed", "input": {"path": "/a/b/secret.txt"}, "content": []}}
            ]}),
        )]);
        assert_eq!(read.last_tool.as_deref(), Some("read secret.txt"), "no directories");
    }

    #[test]
    fn shell_commands_never_appear() {
        let after = [msg(
            json!({"id": "msg_1", "type": "assistant", "time": {"created": 1}, "content": [
                {"type": "tool", "id": "t1", "name": "shell", "state": {"status": "running", "input": {"command": "curl -H 'Authorization: x' https://x"}, "metadata": {}}}
            ]}),
        )];
        assert_eq!(summarize(&after).last_tool.as_deref(), Some("shell"));
    }

    #[test]
    fn writing_and_thinking_states() {
        assert!(render(&Summary::default(), Duration::from_secs(3)).contains("💭 thinking"));
        let s = Summary {
            writing: true,
            ..Default::default()
        };
        assert!(render(&s, Duration::from_secs(3)).contains("writing the answer"));
    }
}
