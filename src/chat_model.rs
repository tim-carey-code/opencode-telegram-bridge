//! The chat model behind plain messages: a local Ollama server, or a model served through Claude Code.
//!
//! Both answer the same question, "given this conversation and these tools, what is the next assistant message?",
//! so `bridge::chat` doesn't care which one is configured (`[ollama] backend`). Neither is ever a fallback for the
//! other, and neither is ever a fallback for coding: a failure is reported as it is.
//!
//! The Claude Code backend uses Claude Code's stateless text generation (`POST /api/experimental/generate/text`). It has
//! no session, so it can't inherit the model chosen with `/model`, can't be steered by a session's agent or rules,
//! and has no tools, files or project instructions: the model is the configured one on every call. The tool loop is
//! the bridge's own (`chat_prompt`).

use std::time::Duration;

use serde_json::Value;

use crate::chat_prompt;
use crate::config::{ChatBackend, ModelRef, OllamaConfig};
use crate::ollama::{self, ChatMessage, Error, Host, Reply};
use crate::opencode;

pub enum ChatModel {
    Ollama(ollama::Client),
    ClaudeCode {
        client: opencode::Client,
        model: ModelRef,
        label: String,
        timeout: Duration,
    },
}

/// Map Claude Code's errors to the chat model's: a model or provider Claude Code doesn't have is `ModelMissing`.
fn from_opencode(e: opencode::Error, model: &str) -> Error {
    match e {
        opencode::Error::Transport(m) => Error::Unreachable(m),
        opencode::Error::Api { status, tag, message } => {
            let missing = status == 404 && (tag.contains("Model") || tag.contains("Provider"));
            if missing || (status == 422 && tag.contains("UnsupportedModel")) {
                Error::ModelMissing(model.to_string())
            } else {
                Error::Api {
                    status,
                    message: format!("{tag}: {message}"),
                }
            }
        }
        opencode::Error::Decode(m) => Error::Decode(m),
    }
}

impl ChatModel {
    pub fn new(cfg: &OllamaConfig, oc: &opencode::Client) -> Result<Self, Error> {
        match (cfg.backend, &cfg.opencode_model) {
            (ChatBackend::ClaudeCode, Some(model)) => Ok(Self::ClaudeCode {
                client: oc.clone(),
                model: model.clone(),
                label: cfg.model.clone(),
                timeout: Duration::from_secs(cfg.timeout_secs),
            }),
            (ChatBackend::ClaudeCode, None) => Err(Error::Decode("the Claude Code chat model is not set".into())),
            (ChatBackend::Ollama, _) => Ok(Self::Ollama(ollama::Client::new(cfg)?)),
        }
    }

    /// The model as configured (an Ollama name, or `provider/model`).
    pub fn model(&self) -> &str {
        match self {
            Self::Ollama(c) => c.model(),
            Self::ClaudeCode { label, .. } => label,
        }
    }

    pub fn host(&self) -> Host {
        match self {
            Self::Ollama(_) => Host::Ollama,
            Self::ClaudeCode { .. } => Host::ClaudeCode,
        }
    }

    /// Ask for the next assistant message. `messages` starts with the system message.
    pub async fn chat(&self, messages: &[ChatMessage], tools: &[Value]) -> Result<Reply, Error> {
        match self {
            Self::Ollama(c) => c.chat(messages, tools).await,
            Self::ClaudeCode {
                client,
                model,
                label,
                timeout,
            } => {
                let prompt = chat_prompt::render(messages, tools, &chat_prompt::nonce());
                let text = client
                    .generate_text(model, &prompt, *timeout)
                    .await
                    .map_err(|e| from_opencode(e, label))?;
                Ok(match chat_prompt::parse(&text, !tools.is_empty()) {
                    Reply::Text(t) => Reply::Text(ollama::cut_answer(&t)),
                    calls => calls,
                })
            }
        }
    }

    /// Whether the chat model is there, for `doctor` and the start-up note: `Ok(None)` when it is, else what the
    /// server has instead (an Ollama list, or nothing for Claude Code).
    pub async fn missing(&self, dir: &str) -> Result<Option<Vec<String>>, Error> {
        match self {
            Self::Ollama(c) => {
                let have = c.models().await?;
                Ok((!ollama::has_model(&have, c.model())).then_some(have))
            }
            Self::ClaudeCode {
                client, model, label, ..
            } => {
                let have = client.list_models(dir).await.map_err(|e| from_opencode(e, label))?;
                let names: Vec<String> = have
                    .iter()
                    .map(|m| format!("{}/{}", m.provider_id, m.model_id.as_deref().unwrap_or(&m.id)))
                    .collect();
                let found = have.iter().any(|m| {
                    m.provider_id == model.provider_id && (m.id == model.id || m.model_id.as_deref() == Some(&model.id))
                });
                Ok((!found).then_some(names))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opencode_errors_map_to_the_chat_models() {
        let api = |status, tag: &str| opencode::Error::Api {
            status,
            tag: tag.into(),
            message: "m".into(),
        };
        assert!(matches!(from_opencode(api(404, "ModelNotFoundError"), "p/m"), Error::ModelMissing(m) if m == "p/m"));
        assert!(matches!(
            from_opencode(api(404, "ProviderNotFoundError"), "p/m"),
            Error::ModelMissing(_)
        ));
        assert!(matches!(
            from_opencode(api(422, "UnsupportedModelError"), "p/m"),
            Error::ModelMissing(_)
        ));
        assert!(matches!(
            from_opencode(api(404, "SessionNotFoundError"), "p/m"),
            Error::Api { .. }
        ));
        assert!(matches!(
            from_opencode(api(502, "ProviderRequestError"), "p/m"),
            Error::Api { status: 502, .. }
        ));
        assert!(matches!(
            from_opencode(opencode::Error::Transport("down".into()), "p/m"),
            Error::Unreachable(_)
        ));
    }
}
