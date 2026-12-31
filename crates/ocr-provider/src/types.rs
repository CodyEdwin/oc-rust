//! Shared provider, message, tool and stream types.

use serde::{Deserialize, Serialize};

/// Wire protocols supported by OpenCode Go and direct providers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Protocol {
    /// OpenAI Chat Completions (`/chat/completions`).
    ChatCompletions,
    /// OpenAI Responses (`/responses`).
    Responses,
    /// Anthropic Messages (`/messages`).
    Messages,
    /// Google Gemini `streamGenerateContent`.
    GenerateContent,
}

impl Protocol {
    /// Parse protocol names used in Go catalogs and config.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_lowercase().as_str() {
            "chat-completions" | "chat_completions" | "chatcompletions" | "openai-compatible" | "chat" => {
                Some(Self::ChatCompletions)
            }
            "responses" | "openai-responses" | "openai" => Some(Self::Responses),
            "messages" | "anthropic" | "anthropic-messages" => Some(Self::Messages),
            "generate-content" | "generate_content" | "generatecontent" | "google" | "gemini" => {
                Some(Self::GenerateContent)
            }
            _ => None,
        }
    }

    /// Canonical config name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ChatCompletions => "chat-completions",
            Self::Responses => "responses",
            Self::Messages => "messages",
            Self::GenerateContent => "generate-content",
        }
    }

    /// Protocol base suffix under an OpenCode Go root.
    pub fn go_base_suffix(self) -> &'static str {
        match self {
            Self::ChatCompletions | Self::Responses => "/openai/v1",
            Self::Messages => "/anthropic/v1",
            Self::GenerateContent => "/google/v1beta",
        }
    }
}

/// A model entry resolved from the Go catalog, built-in catalog or config.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Model {
    /// Provider id (`opencode-go`, `openai`, `anthropic`, ...).
    pub provider: String,
    /// Model id within the provider (may contain slashes for OpenRouter).
    pub id: String,
    /// Human-readable name.
    pub name: String,
    /// Wire protocol for generation.
    pub protocol: Protocol,
    /// Full base URL for this protocol (for Go, includes protocol suffix).
    pub base_url: String,
    /// Context window in tokens.
    pub context_limit: u64,
    /// Maximum output tokens.
    pub output_limit: u64,
    /// Tool calling supported.
    pub tools: bool,
    /// Reasoning controls supported.
    pub reasoning: bool,
    /// Reasoning effort options advertised by Go.
    #[serde(default)]
    pub reasoning_efforts: Vec<String>,
    /// Input modalities (`text`, `image/png`, ...).
    #[serde(default)]
    pub input_modalities: Vec<String>,
    /// USD per million input tokens, when known.
    #[serde(default)]
    pub cost_input: Option<f64>,
    /// USD per million output tokens, when known.
    #[serde(default)]
    pub cost_output: Option<f64>,
    /// USD per million cached input tokens, when known.
    #[serde(default)]
    pub cost_cache_read: Option<f64>,
}

impl Model {
    /// `provider/model` reference used by config and CLI.
    pub fn reference(&self) -> String {
        format!("{}/{}", self.provider, self.id)
    }
}

/// Tool call produced by the model.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolCall {
    /// Provider call id (or synthesized stable id for protocols without one).
    pub id: String,
    /// Tool name.
    pub name: String,
    /// Raw JSON arguments string.
    pub arguments: String,
}

/// Schema of a tool offered to the model.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolSpec {
    /// Tool name.
    pub name: String,
    /// Description shown to the model.
    pub description: String,
    /// JSON Schema for the arguments object.
    pub parameters: serde_json::Value,
}

/// Message role in the provider-neutral transcript.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// End-user input.
    User,
    /// Assistant text and/or tool calls.
    Assistant,
    /// Tool result.
    Tool,
}

/// One provider-neutral conversation message.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProviderMessage {
    /// Role.
    pub role: Role,
    /// Text content (assistant text, user prompt, or tool output).
    pub text: String,
    /// Assistant reasoning summary, kept for persistence/UI. Not replayed by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    /// Assistant tool calls.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    /// Tool call id for tool result messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Tool name for tool result messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
}

impl ProviderMessage {
    /// User message.
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            text: text.into(),
            reasoning: None,
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
        }
    }

    /// Assistant message with optional reasoning and tool calls.
    pub fn assistant(text: impl Into<String>, reasoning: Option<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            role: Role::Assistant,
            text: text.into(),
            reasoning,
            tool_calls,
            tool_call_id: None,
            tool_name: None,
        }
    }

    /// Tool result message.
    pub fn tool_result(
        tool_call_id: impl Into<String>,
        tool_name: impl Into<String>,
        text: impl Into<String>,
    ) -> Self {
        Self {
            role: Role::Tool,
            text: text.into(),
            reasoning: None,
            tool_calls: Vec::new(),
            tool_call_id: Some(tool_call_id.into()),
            tool_name: Some(tool_name.into()),
        }
    }
}

/// Token usage reported by a provider.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Usage {
    /// Fresh (uncached) input tokens, or total input when cache fields are zero.
    pub input_tokens: u64,
    /// Output tokens.
    pub output_tokens: u64,
    /// Cached input tokens read.
    pub cache_read_tokens: u64,
    /// Cache-write input tokens.
    pub cache_write_tokens: u64,
}

impl Usage {
    /// Total tokens counted for statistics.
    pub fn total(&self) -> u64 {
        self.input_tokens + self.output_tokens + self.cache_read_tokens + self.cache_write_tokens
    }
}

/// Normalized streaming event emitted by every protocol parser.
#[derive(Clone, Debug, PartialEq)]
pub enum StreamEvent {
    /// Assistant visible text delta.
    TextDelta(String),
    /// Assistant reasoning/thinking delta.
    ReasoningDelta(String),
    /// Tool call delta; fields are fragments to be accumulated by index.
    ToolCallDelta {
        /// Provider content/tool index.
        index: usize,
        /// Call id, when first seen.
        id: Option<String>,
        /// Tool name fragment, when first seen.
        name: Option<String>,
        /// JSON arguments fragment.
        arguments_delta: String,
    },
    /// Normal end of one model response.
    Finish {
        /// Provider finish reason (`stop`, `tool_calls`, `max_tokens`, ...).
        reason: Option<String>,
    },
    /// Token usage update (the latest value wins).
    Usage(Usage),
}

/// One generation request in provider-neutral form.
#[derive(Clone, Debug)]
pub struct ChatRequest {
    /// Resolved model.
    pub model: Model,
    /// Stable session id used for `x-opencode-session` and affinity headers.
    pub session_id: String,
    /// System prompt / instructions.
    pub system: String,
    /// Conversation messages (without duplicate system message).
    pub messages: Vec<ProviderMessage>,
    /// Tools offered to the model.
    pub tools: Vec<ToolSpec>,
    /// Optional output token cap.
    pub max_tokens: Option<u32>,
    /// Optional sampling temperature.
    pub temperature: Option<f32>,
    /// Optional reasoning effort (`low`, `medium`, `high`, `max`).
    pub reasoning_effort: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_aliases_and_serde() {
        for (input, expected) in [
            ("chat-completions", Protocol::ChatCompletions),
            ("responses", Protocol::Responses),
            ("messages", Protocol::Messages),
            ("anthropic", Protocol::Messages),
            ("generate-content", Protocol::GenerateContent),
            ("gemini", Protocol::GenerateContent),
        ] {
            assert_eq!(Protocol::parse(input), Some(expected));
        }
        let json = serde_json::to_string(&Protocol::ChatCompletions).unwrap();
        assert_eq!(json, "\"chat-completions\"");
        assert_eq!(
            serde_json::from_str::<Protocol>("\"chat-completions\"").unwrap(),
            Protocol::ChatCompletions
        );
    }
}
