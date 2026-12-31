//! Google Gemini `streamGenerateContent` request building and streaming parser.
//!
//! Used by Go models whose recommended API is `generate-content` and by direct
//! Gemini API keys. Tool calls arrive complete in a single chunk as `functionCall`.

use crate::types::{ChatRequest, Role, StreamEvent, Usage};
use crate::ProviderError;
use serde_json::{json, Map, Value};

/// Build a streaming `streamGenerateContent` body.
pub fn build_body(req: &ChatRequest) -> Value {
    let mut contents: Vec<Value> = Vec::new();
    let mut index = 0usize;
    while index < req.messages.len() {
        let message = &req.messages[index];
        match message.role {
            Role::User => {
                contents.push(json!({"role": "user", "parts": [{"text": message.text}]}));
                index += 1;
            }
            Role::Assistant => {
                let mut parts: Vec<Value> = Vec::new();
                if !message.text.is_empty() {
                    parts.push(json!({"text": message.text}));
                }
                for call in &message.tool_calls {
                    let args: Value = serde_json::from_str(&call.arguments).unwrap_or_else(|_| json!({}));
                    parts.push(json!({"functionCall": {"name": call.name, "args": args}}));
                }
                if parts.is_empty() {
                    parts.push(json!({"text": ""}));
                }
                contents.push(json!({"role": "model", "parts": parts}));
                index += 1;
            }
            Role::Tool => {
                let mut parts: Vec<Value> = Vec::new();
                while index < req.messages.len() && req.messages[index].role == Role::Tool {
                    let tool = &req.messages[index];
                    let name = tool.tool_name.clone().unwrap_or_else(|| "tool".to_string());
                    parts.push(json!({
                        "functionResponse": {"name": name, "response": {"result": tool.text}}
                    }));
                    index += 1;
                }
                contents.push(json!({"role": "user", "parts": parts}));
            }
        }
    }

    let mut body = Map::new();
    if !req.system.trim().is_empty() {
        body.insert(
            "system_instruction".into(),
            json!({"parts": [{"text": req.system}]}),
        );
    }
    body.insert("contents".into(), Value::Array(contents));
    if !req.tools.is_empty() {
        let declarations: Vec<Value> = req
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.parameters,
                })
            })
            .collect();
        body.insert("tools".into(), json!([{"functionDeclarations": declarations}]));
    }
    let mut generation = Map::new();
    if let Some(temperature) = req.temperature {
        generation.insert("temperature".into(), json!(temperature));
    }
    if let Some(max_tokens) = req.max_tokens {
        generation.insert("maxOutputTokens".into(), json!(max_tokens));
    }
    if !generation.is_empty() {
        body.insert("generationConfig".into(), Value::Object(generation));
    }
    Value::Object(body)
}

/// Streaming parser for Gemini SSE chunks.
#[derive(Debug, Default)]
pub struct GeminiParser {
    next_tool: usize,
    finished: bool,
}

impl GeminiParser {
    /// Create a parser for one response.
    pub fn new() -> Self {
        Self::default()
    }

    /// Parse one SSE `data` payload.
    pub fn parse_data(&mut self, data: &str) -> Result<Vec<StreamEvent>, ProviderError> {
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" {
            return Ok(Vec::new());
        }
        let value: Value = serde_json::from_str(data)
            .map_err(|e| ProviderError::Stream(format!("gemini chunk JSON: {e}")))?;
        if let Some(error) = value.get("error").filter(|e| !e.is_null()) {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("gemini stream error");
            return Err(ProviderError::Stream(message.to_string()));
        }
        let mut events = Vec::new();
        if let Some(block) = value
            .pointer("/promptFeedback/blockReason")
            .and_then(Value::as_str)
        {
            return Err(ProviderError::Stream(format!("prompt blocked: {block}")));
        }
        if let Some(candidate) = value.get("candidates").and_then(|c| c.get(0)) {
            if let Some(parts) = candidate.pointer("/content/parts").and_then(Value::as_array) {
                for part in parts {
                    if let Some(text) = part.get("text").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                        if part.get("thought").and_then(Value::as_bool).unwrap_or(false) {
                            events.push(StreamEvent::ReasoningDelta(text.to_string()));
                        } else {
                            events.push(StreamEvent::TextDelta(text.to_string()));
                        }
                    }
                    if let Some(call) = part.get("functionCall") {
                        let name = call.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                        let args = call.get("args").cloned().unwrap_or_else(|| json!({}));
                        let index = self.next_tool;
                        self.next_tool += 1;
                        events.push(StreamEvent::ToolCallDelta {
                            index,
                            id: Some(format!("call_gemini_{index}")),
                            name: Some(name),
                            arguments_delta: args.to_string(),
                        });
                    }
                }
            }
            if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
                if !self.finished {
                    self.finished = true;
                    events.push(StreamEvent::Finish {
                        reason: Some(map_finish_reason(reason)),
                    });
                }
            }
        }
        if let Some(usage) = value.get("usageMetadata").filter(|u| !u.is_null()) {
            let prompt = usage.get("promptTokenCount").and_then(Value::as_u64).unwrap_or(0);
            let output = usage
                .get("candidatesTokenCount")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cached = usage
                .get("cachedContentTokenCount")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            events.push(StreamEvent::Usage(Usage {
                input_tokens: prompt.saturating_sub(cached),
                output_tokens: output,
                cache_read_tokens: cached,
                cache_write_tokens: 0,
            }));
        }
        Ok(events)
    }
}

fn map_finish_reason(reason: &str) -> String {
    match reason {
        "STOP" => "stop".into(),
        "MAX_TOKENS" => "max_tokens".into(),
        other => other.to_lowercase(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Model, Protocol, ProviderMessage, ToolCall, ToolSpec};

    #[test]
    fn builds_contents_tools_and_generation_config() {
        let model = Model {
            provider: "opencode-go".into(),
            id: "gemini-4-argon".into(),
            name: "Gemini".into(),
            protocol: Protocol::GenerateContent,
            base_url: "http://x/google/v1beta".into(),
            context_limit: 1_000_000,
            output_limit: 65_536,
            tools: true,
            reasoning: true,
            reasoning_efforts: vec![],
            input_modalities: vec![],
            cost_input: None,
            cost_output: None,
            cost_cache_read: None,
        };
        let req = ChatRequest {
            model,
            session_id: "ses_g".into(),
            system: "sys".into(),
            messages: vec![
                ProviderMessage::user("hi"),
                ProviderMessage::assistant(
                    "calling",
                    None,
                    vec![ToolCall {
                        id: "c1".into(),
                        name: "read".into(),
                        arguments: "{\"path\":\"a\"}".into(),
                    }],
                ),
                ProviderMessage::tool_result("c1", "read", "A"),
                ProviderMessage::tool_result("c2", "grep", "B"),
            ],
            tools: vec![ToolSpec {
                name: "read".into(),
                description: "Read".into(),
                parameters: json!({"type": "object"}),
            }],
            max_tokens: Some(256),
            temperature: Some(0.2),
            reasoning_effort: None,
        };
        let body = build_body(&req);
        assert_eq!(body["system_instruction"]["parts"][0]["text"], "sys");
        assert_eq!(body["contents"][1]["parts"][1]["functionCall"]["name"], "read");
        assert_eq!(
            body["contents"][1]["parts"][1]["functionCall"]["args"]["path"],
            "a"
        );
        // Consecutive tool results share one user turn.
        assert_eq!(body["contents"].as_array().unwrap().len(), 3);
        assert_eq!(body["contents"][2]["parts"].as_array().unwrap().len(), 2);
        assert_eq!(
            body["contents"][2]["parts"][0]["functionResponse"]["response"]["result"],
            "A"
        );
        assert_eq!(body["tools"][0]["functionDeclarations"][0]["name"], "read");
        assert_eq!(body["generationConfig"]["maxOutputTokens"], 256);
    }

    #[test]
    fn parses_thought_text_function_call_and_usage() {
        let mut parser = GeminiParser::new();
        let evs = parser
            .parse_data(
                r#"{"candidates":[{"content":{"parts":[{"text":"thinking","thought":true},{"text":"Hello"}]}}]}"#,
            )
            .unwrap();
        assert_eq!(
            evs,
            vec![
                StreamEvent::ReasoningDelta("thinking".into()),
                StreamEvent::TextDelta("Hello".into())
            ]
        );
        let evs = parser
            .parse_data(
                r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"read","args":{"path":"a"}}}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":80,"candidatesTokenCount":12,"cachedContentTokenCount":30}}"#,
            )
            .unwrap();
        assert_eq!(
            evs,
            vec![
                StreamEvent::ToolCallDelta {
                    index: 0,
                    id: Some("call_gemini_0".into()),
                    name: Some("read".into()),
                    arguments_delta: "{\"path\":\"a\"}".into()
                },
                StreamEvent::Finish {
                    reason: Some("stop".into())
                },
                StreamEvent::Usage(Usage {
                    input_tokens: 50,
                    output_tokens: 12,
                    cache_read_tokens: 30,
                    cache_write_tokens: 0
                })
            ]
        );
    }
}
