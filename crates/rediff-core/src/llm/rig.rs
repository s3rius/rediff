//! The real [`LlmClient`](super::LlmClient) on `rig-core`: `OpenAI` on the
//! Chat Completions wire — the one endpoint every OpenAI-shaped gateway
//! serves, not Responses — and Anthropic on the Messages wire. Structured
//! output rides the request schema derived from the response type, so prose
//! is never parsed. The conversation history rides the request as-is: the
//! last message is the turn being answered, the rest is context.

use rig_core::Model;
use rig_core::completion::{CompletionRequest, Effort, Message as RigMessage};
use rig_core::error::ProviderError;
use rig_core::providers::anthropic::{AnthropicConfig, Messages};
use rig_core::providers::openai::OpenAIConfig;
use rig_core::providers::openai::wire::Chat;
use secrecy::ExposeSecret;

use crate::config::{ApiType, LlmConfig, Reasoning};
use crate::llm::{LlmChunking, LlmClient, LlmError, Message, SYSTEM_PROMPT};

/// The configured provider's model on its wire. Boxed: the two wires
/// differ greatly in size.
enum RigWire {
    /// Chat Completions — broadest proxy/dialect compatibility.
    OpenAi(Box<Model<Chat>>),
    /// Anthropic Messages.
    Anthropic(Box<Model<Messages>>),
}

/// rig-core's [`LlmClient`]: the configured provider, model, reasoning
/// level and output schema. Construction is offline; the network is touched
/// only by a [`complete`](LlmClient::complete) call.
pub struct RigClient {
    wire: RigWire,
    reasoning: rig_core::completion::Reasoning,
    schema: schemars::Schema,
}

impl RigClient {
    /// The client for `config`'s provider, model, reasoning and schema.
    #[must_use]
    pub fn new(config: &LlmConfig) -> Self {
        let wire = match config.api_type {
            // Chat Completions via `chat` — whatever the dialect's default
            // route is, the wire stays the one every gateway serves.
            ApiType::OpenAi => RigWire::OpenAi(Box::new(
                OpenAIConfig::new(config.api_key.expose_secret())
                    .with_base_url(&config.base_url)
                    .client()
                    .chat(&config.model),
            )),
            ApiType::Anthropic => RigWire::Anthropic(Box::new(
                AnthropicConfig::new(config.api_key.expose_secret())
                    .with_base_url(&config.base_url)
                    .client()
                    .completion(&config.model),
            )),
        };
        Self {
            wire,
            reasoning: map_reasoning(config.reasoning),
            schema: schema(),
        }
    }
}

impl LlmClient for RigClient {
    async fn complete(&mut self, messages: &[Message]) -> Result<LlmChunking, LlmError> {
        // The last message is the turn being answered; everything before it
        // is context that rides along in order.
        let Some((prompt, history)) = messages.split_last() else {
            return Err(LlmError::Fatal(
                "an empty conversation has no turn to answer".to_owned(),
            ));
        };
        let mut request = CompletionRequest::new(to_rig_message(prompt));
        for message in history {
            request = request.message(to_rig_message(message));
        }
        let request = request
            .preamble(SYSTEM_PROMPT)
            .output_schema(self.schema.clone())
            .reasoning(self.reasoning);

        let response = match &self.wire {
            RigWire::OpenAi(model) => model.call(request).await,
            RigWire::Anthropic(model) => model.call(request).await,
        }
        .map_err(|err| map_provider_error(&err))?;

        // Structured output constrains the answer where the provider honours
        // the schema; a provider that ignored it answers prose, and prose is
        // never parsed — that failure is fatal.
        serde_json::from_str(&response.text())
            .map_err(|err| LlmError::Fatal(format!("the model answered outside its schema: {err}")))
    }
}

/// One conversation turn onto rig's message type.
fn to_rig_message(message: &Message) -> RigMessage {
    match message {
        Message::User(text) => RigMessage::user(text.clone()),
        Message::Assistant(text) => RigMessage::assistant(text.clone()),
    }
}

/// rig's provider error → the retry classification: a context window the
/// request outgrew is fatal with a clear message, transient failures
/// (429/5xx/network) are retryable, everything else is fatal.
fn map_provider_error(err: &ProviderError) -> LlmError {
    let report = err.report();
    if report.is_context_overflow() {
        return LlmError::Fatal(format!(
            "the summaries do not fit the model's context window: {}",
            report.message
        ));
    }
    if err.is_retryable() {
        LlmError::Transient(err.to_string())
    } else {
        LlmError::Fatal(err.to_string())
    }
}

/// The config's reasoning level → rig's portable effort. Model/level
/// combos a provider cannot honour surface through rig's default
/// `OnUnsupported::Error` policy as a clear error.
fn map_reasoning(reasoning: Reasoning) -> rig_core::completion::Reasoning {
    match reasoning {
        Reasoning::Low => Effort::Low.into(),
        Reasoning::Medium => Effort::Medium.into(),
        Reasoning::High => Effort::High.into(),
        Reasoning::XHigh => Effort::XHigh.into(),
    }
}

/// The output schema: derived from the response type, so the contract and
/// its enforcement cannot drift.
fn schema() -> schemars::Schema {
    let generator = schemars::generate::SchemaGenerator::default();
    generator.into_root_schema_for::<LlmChunking>()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_covers_the_contract() {
        let value = serde_json::to_value(schema()).expect("schema serializes");
        let text = value.to_string();
        for field in ["chunks", "hunks", "test_hunks", "title"] {
            assert!(text.contains(field), "schema misses `{field}`: {text}");
        }
    }

    #[test]
    fn reasoning_levels_map_to_portable_effort() {
        use rig_core::completion::Reasoning as RigReasoning;
        assert_eq!(
            map_reasoning(Reasoning::Low),
            RigReasoning::Effort(Effort::Low)
        );
        assert_eq!(
            map_reasoning(Reasoning::Medium),
            RigReasoning::Effort(Effort::Medium)
        );
        assert_eq!(
            map_reasoning(Reasoning::High),
            RigReasoning::Effort(Effort::High)
        );
        assert_eq!(
            map_reasoning(Reasoning::XHigh),
            RigReasoning::Effort(Effort::XHigh)
        );
    }

    #[test]
    fn rig_diagnostics_are_fatal_not_retryable() {
        // A rig diagnostic (`ProviderError::Provider`) is never classified
        // retryable: it surfaces at once.
        let err = map_provider_error(&ProviderError::Provider("boom".to_owned()));
        match err {
            LlmError::Fatal(message) => assert!(message.contains("boom"), "{message}"),
            LlmError::Transient(message) => panic!("expected Fatal, got Transient({message})"),
        }
    }
}
