//! OpenAI Chat Completions request building and streaming parser.
//!
//! Used by Go `chat-completions` models, OpenRouter and generic OpenAI-compatible
//! endpoints. Handles `reasoning_content`/`reasoning` deltas and streamed tool calls.

use crate::types::{ChatRequest, ProviderMessage, Role, StreamEvent, Usage};
use crate::ProviderError;
use serde_json::{json, Map, Value};

/// Build a streaming Chat Completions request body.
pub fn build_body(req: &ChatRequest) -> Value {
    let mut messages: Vec<Value> = Vec::new();
    if !req.system.trim().is_empty() {
        messages.push(json!({"role": "system", "content": req.system}));
    }
    for message in &req.messages {
        messages.push(wire_message(message));
    }
    let mut body = Map::new();
    body.insert("model".into(), json!(req.model.id));
    body.insert("messages".into(), Value::Array(messages));
    body.insert("stream".into(), json!(true));
    // Ask compatible servers for usage in the final chunk.
    body.insert("stream_options".into(), json!({"include_usage": true}));
    if !req.tools.is_empty() {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "function": {
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.parameters,
                    }
                })
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
        body.insert("tool_choice".into(), json!("auto"));
    }
    if let Some(max_tokens) = req.max_tokens {
        body.insert("max_tokens".into(), json!(max_tokens));
    }
    if let Some(temperature) = req.temperature {
        body.insert("temperature".into(), json!(temperature));
    }
    if let Some(effort) = &req.reasoning_effort {
        body.insert("reasoning_effort".into(), json!(effort));
    }
    Value::Object(body)
}

fn wire_message(message: &ProviderMessage) -> Value {
    match message.role {
        Role::User => json!({"role": "user", "content": message.text}),
        Role::Assistant => {
            let mut obj = Map::new();
            obj.insert("role".into(), json!("assistant"));
            if message.tool_calls.is_empty() {
                obj.insert("content".into(), json!(message.text));
            } else {
                // Some compatible servers reject an empty string with tool calls; null is standard.
                let content = if message.text.is_empty() {
                    Value::Null
                } else {
                    json!(message.text)
                };
                obj.insert("content".into(), content);
                let calls: Vec<Value> = message
                    .tool_calls
                    .iter()
                    .map(|call| {
                        json!({
                            "id": call.id,
                            "type": "function",
                            "function": {"name": call.name, "arguments": call.arguments}
                        })
                    })
                    .collect();
                obj.insert("tool_calls".into(), Value::Array(calls));
            }
            Value::Object(obj)
        }
        Role::Tool => json!({
            "role": "tool",
            "tool_call_id": message.tool_call_id.clone().unwrap_or_default(),
            "content": message.text,
        }),
    }
}

/// Streaming parser for Chat Completions chunks.
#[derive(Debug, Default)]
pub struct ChatParser {
    finish_reason: Option<String>,
    finished: bool,
}

impl ChatParser {
    /// Create a parser for one response.
    pub fn new() -> Self {
        Self::default()
    }

    /// Parse one SSE `data` payload.
    pub fn parse_data(&mut self, data: &str) -> Result<Vec<StreamEvent>, ProviderError> {
        let data = data.trim();
        if data.is_empty() {
            return Ok(Vec::new());
        }
        if data == "[DONE]" {
            if self.finished {
                return Ok(Vec::new());
            }
            self.finished = true;
            return Ok(vec![StreamEvent::Finish {
                reason: self.finish_reason.take(),
            }]);
        }
        let value: Value =
            serde_json::from_str(data).map_err(|e| ProviderError::Stream(format!("chat chunk JSON: {e}")))?;
        if let Some(error) = value.get("error").filter(|e| !e.is_null()) {
            return Err(ProviderError::Stream(error_message(error)));
        }
        let mut events = Vec::new();
        if let Some(usage) = value.get("usage").filter(|u| !u.is_null()) {
            events.push(StreamEvent::Usage(parse_usage(usage)));
        }
        let Some(choice) = value.get("choices").and_then(|c| c.get(0)) else {
            return Ok(events);
        };
        if let Some(delta) = choice.get("delta") {
            if let Some(text) = content_text(delta.get("content")) {
                if !text.is_empty() {
                    events.push(StreamEvent::TextDelta(text));
                }
            }
            // OpenCode-compatible servers use reasoning_content; others use reasoning or thinking.
            for key in ["reasoning_content", "reasoning", "thinking"] {
                if let Some(text) = delta.get(key).and_then(Value::as_str).filter(|t| !t.is_empty()) {
                    events.push(StreamEvent::ReasoningDelta(text.to_string()));
                    break;
                }
            }
            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for (position, call) in calls.iter().enumerate() {
                    let index = call
                        .get("index")
                        .and_then(Value::as_u64)
                        .map(|v| v as usize)
                        .unwrap_or(position);
                    let id = call
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let function = call.get("function");
                    let name = function
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let arguments = function
                        .and_then(|f| f.get("arguments"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if id.is_some()
                        || name.is_some()
                        || !arguments.is_empty()
                        || call.get("function").is_some()
                    {
                        events.push(StreamEvent::ToolCallDelta {
                            index,
                            id,
                            name,
                            arguments_delta: arguments,
                        });
                    }
                }
            }
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            self.finish_reason = Some(reason.to_string());
            if !self.finished {
                self.finished = true;
                events.push(StreamEvent::Finish {
                    reason: Some(reason.to_string()),
                });
            }
        }
        Ok(events)
    }
}

fn content_text(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) => Some(text.clone()),
        Value::Array(parts) => {
            let mut out = String::new();
            for part in parts {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    out.push_str(text);
                }
            }
            if out.is_empty() {
                None
            } else {
                Some(out)
            }
        }
        _ => None,
    }
}

fn parse_usage(usage: &Value) -> Usage {
    let prompt = usage
        .get("prompt_tokens")
        .or_else(|| usage.get("input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let completion = usage
        .get("completion_tokens")
        .or_else(|| usage.get("output_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached = usage
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .or_else(|| {
            usage
                .get("input_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
        })
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Usage {
        input_tokens: prompt.saturating_sub(cached),
        output_tokens: completion,
        cache_read_tokens: cached,
        cache_write_tokens: 0,
    }
}

fn error_message(error: &Value) -> String {
    error
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_wire_messages_with_tools_and_tool_results() {
        let req = ChatRequest {
            model: crate::types::Model {
                provider: "opencode-go".into(),
                id: "kimi-k3".into(),
                name: "Kimi".into(),
                protocol: crate::types::Protocol::ChatCompletions,
                base_url: "http://x/openai/v1".into(),
                context_limit: 1000,
                output_limit: 1000,
                tools: true,
                reasoning: true,
                reasoning_efforts: vec![],
                input_modalities: vec![],
                cost_input: None,
                cost_output: None,
                cost_cache_read: None,
            },
            session_id: "ses_test".into(),
            system: "sys".into(),
            messages: vec![
                ProviderMessage::user("hi"),
                ProviderMessage::assistant(
                    "",
                    None,
                    vec![crate::types::ToolCall {
                        id: "call_1".into(),
                        name: "read".into(),
                        arguments: "{\"path\":\"a\"}".into(),
                    }],
                ),
                ProviderMessage::tool_result("call_1", "read", "contents"),
            ],
            tools: vec![crate::types::ToolSpec {
                name: "read".into(),
                description: "Read a file".into(),
                parameters: json!({"type": "object"}),
            }],
            max_tokens: None,
            temperature: None,
            reasoning_effort: None,
        };
        let body = build_body(&req);
        assert_eq!(body["model"], "kimi-k3");
        assert_eq!(body["stream"], true);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][2]["content"], Value::Null);
        assert_eq!(body["messages"][2]["tool_calls"][0]["function"]["name"], "read");
        assert_eq!(body["messages"][3]["tool_call_id"], "call_1");
        assert_eq!(body["tools"][0]["function"]["name"], "read");
    }

    #[test]
    fn parses_text_reasoning_tool_calls_and_usage() {
        let mut parser = ChatParser::new();
        let evs = parser
            .parse_data(r#"{"choices":[{"delta":{"reasoning_content":"think","content":"Hel"}}]}"#)
            .unwrap();
        assert_eq!(
            evs,
            vec![
                StreamEvent::TextDelta("Hel".into()),
                StreamEvent::ReasoningDelta("think".into())
            ]
        );
        let evs = parser
            .parse_data(
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","function":{"name":"read","arguments":"{\"pa"}}]}}]}"#,
            )
            .unwrap();
        assert_eq!(
            evs,
            vec![StreamEvent::ToolCallDelta {
                index: 0,
                id: Some("call_a".into()),
                name: Some("read".into()),
                arguments_delta: "{\"pa".into()
            }]
        );
        let evs = parser
            .parse_data(
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"th\":\"x\"}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":100,"completion_tokens":20,"prompt_tokens_details":{"cached_tokens":40}}}"#,
            )
            .unwrap();
        assert_eq!(
            evs,
            vec![
                StreamEvent::Usage(Usage {
                    input_tokens: 60,
                    output_tokens: 20,
                    cache_read_tokens: 40,
                    cache_write_tokens: 0
                }),
                StreamEvent::ToolCallDelta {
                    index: 0,
                    id: None,
                    name: None,
                    arguments_delta: "th\":\"x\"}".into()
                },
                StreamEvent::Finish {
                    reason: Some("tool_calls".into())
                }
            ]
        );
        // [DONE] after a finish_reason does not duplicate Finish.
        assert!(parser.parse_data("[DONE]").unwrap().is_empty());
    }

    #[test]
    fn surfaces_error_payloads() {
        let mut parser = ChatParser::new();
        let err = parser
            .parse_data(r#"{"error":{"message":"limited"}}"#)
            .unwrap_err();
        assert!(err.to_string().contains("limited"));
    }
}
