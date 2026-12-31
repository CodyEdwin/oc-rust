//! OpenAI Responses API request building and streaming parser.
//!
//! Used by Go `responses` models (for example grok, gpt-5.6-luna, muse-ember).
//! Function calls arrive as `function_call` output items with streamed argument deltas.

use crate::types::{ChatRequest, Role, StreamEvent, Usage};
use crate::ProviderError;
use serde_json::{json, Map, Value};
use std::collections::HashMap;

/// Build a streaming Responses request body.
pub fn build_body(req: &ChatRequest) -> Value {
    let mut input: Vec<Value> = Vec::new();
    for message in &req.messages {
        match message.role {
            Role::User => input.push(json!({
                "role": "user",
                "content": [{"type": "input_text", "text": message.text}]
            })),
            Role::Assistant => {
                if !message.text.is_empty() {
                    input.push(json!({
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": message.text}]
                    }));
                }
                for call in &message.tool_calls {
                    input.push(json!({
                        "type": "function_call",
                        "call_id": call.id,
                        "name": call.name,
                        "arguments": call.arguments
                    }));
                }
            }
            Role::Tool => input.push(json!({
                "type": "function_call_output",
                "call_id": message.tool_call_id.clone().unwrap_or_default(),
                "output": message.text
            })),
        }
    }
    let mut body = Map::new();
    body.insert("model".into(), json!(req.model.id));
    body.insert("instructions".into(), json!(req.system));
    body.insert("input".into(), Value::Array(input));
    body.insert("stream".into(), json!(true));
    // Do not retain response state server-side; ocr owns the session transcript.
    body.insert("store".into(), json!(false));
    if !req.tools.is_empty() {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.parameters
                })
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
        body.insert("tool_choice".into(), json!("auto"));
    }
    if let Some(max_tokens) = req.max_tokens {
        body.insert("max_output_tokens".into(), json!(max_tokens));
    }
    if let Some(temperature) = req.temperature {
        body.insert("temperature".into(), json!(temperature));
    }
    if let Some(effort) = &req.reasoning_effort {
        body.insert("reasoning".into(), json!({"effort": effort}));
    }
    Value::Object(body)
}

/// Streaming parser for Responses SSE events.
#[derive(Debug, Default)]
pub struct ResponsesParser {
    item_indices: HashMap<String, usize>,
    next_index: usize,
    finished: bool,
}

impl ResponsesParser {
    /// Create a parser for one response.
    pub fn new() -> Self {
        Self::default()
    }

    fn index_for_output(&mut self, output_index: Option<u64>, item_id: Option<&str>) -> usize {
        if let Some(index) = output_index {
            return index as usize;
        }
        if let Some(id) = item_id {
            if let Some(index) = self.item_indices.get(id) {
                return *index;
            }
            let index = self.next_index;
            self.next_index += 1;
            self.item_indices.insert(id.to_string(), index);
            return index;
        }
        let index = self.next_index;
        self.next_index += 1;
        index
    }

    /// Parse one SSE `data` payload.
    pub fn parse_data(&mut self, data: &str) -> Result<Vec<StreamEvent>, ProviderError> {
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" {
            return Ok(Vec::new());
        }
        let value: Value = serde_json::from_str(data)
            .map_err(|e| ProviderError::Stream(format!("responses chunk JSON: {e}")))?;
        let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
        let mut events = Vec::new();
        match kind {
            "response.output_text.delta" => {
                if let Some(delta) = value
                    .get("delta")
                    .and_then(Value::as_str)
                    .filter(|d| !d.is_empty())
                {
                    events.push(StreamEvent::TextDelta(delta.to_string()));
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(delta) = value
                    .get("delta")
                    .and_then(Value::as_str)
                    .filter(|d| !d.is_empty())
                {
                    events.push(StreamEvent::ReasoningDelta(delta.to_string()));
                }
            }
            "response.output_item.added" => {
                if let Some(item) = value.get("item") {
                    if item.get("type").and_then(Value::as_str) == Some("function_call") {
                        let output_index = value.get("output_index").and_then(Value::as_u64);
                        let item_id = item.get("id").and_then(Value::as_str);
                        let index = self.index_for_output(output_index, item_id);
                        if let Some(id) = item_id {
                            self.item_indices.insert(id.to_string(), index);
                        }
                        let call_id = item
                            .get("call_id")
                            .and_then(Value::as_str)
                            .or_else(|| item.get("id").and_then(Value::as_str))
                            .map(str::to_string);
                        let name = item.get("name").and_then(Value::as_str).map(str::to_string);
                        let args = item
                            .get("arguments")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        events.push(StreamEvent::ToolCallDelta {
                            index,
                            id: call_id,
                            name,
                            arguments_delta: args,
                        });
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                let output_index = value.get("output_index").and_then(Value::as_u64);
                let item_id = value.get("item_id").and_then(Value::as_str);
                let index = self.index_for_output(output_index, item_id);
                let delta = value
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                events.push(StreamEvent::ToolCallDelta {
                    index,
                    id: None,
                    name: None,
                    arguments_delta: delta,
                });
            }
            "response.completed" | "response.incomplete" => {
                let response = value.get("response").cloned().unwrap_or(Value::Null);
                if let Some(usage) = response.get("usage").filter(|u| !u.is_null()) {
                    events.push(StreamEvent::Usage(parse_usage(usage)));
                }
                if !self.finished {
                    self.finished = true;
                    let reason = if kind == "response.incomplete" {
                        Some("incomplete".to_string())
                    } else {
                        response
                            .get("status")
                            .and_then(Value::as_str)
                            .filter(|s| *s != "completed")
                            .map(str::to_string)
                            .or_else(|| Some("stop".to_string()))
                    };
                    events.push(StreamEvent::Finish { reason });
                }
            }
            "response.failed" => {
                let message = value
                    .pointer("/response/error/message")
                    .and_then(Value::as_str)
                    .or_else(|| value.get("message").and_then(Value::as_str))
                    .unwrap_or("response failed");
                return Err(ProviderError::Stream(message.to_string()));
            }
            "error" => {
                let message = value
                    .get("message")
                    .and_then(Value::as_str)
                    .or_else(|| value.pointer("/error/message").and_then(Value::as_str))
                    .unwrap_or("responses stream error");
                return Err(ProviderError::Stream(message.to_string()));
            }
            _ => {}
        }
        Ok(events)
    }
}

fn parse_usage(usage: &Value) -> Usage {
    let input = usage.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let output = usage.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
    let cached = usage
        .pointer("/input_tokens_details/cached_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Usage {
        input_tokens: input.saturating_sub(cached),
        output_tokens: output,
        cache_read_tokens: cached,
        cache_write_tokens: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_function_call_history_and_tools() {
        let req = ChatRequest {
            model: crate::types::Model {
                provider: "opencode-go".into(),
                id: "grok-4.7".into(),
                name: "Grok".into(),
                protocol: crate::types::Protocol::Responses,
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
            session_id: "ses_x".into(),
            system: "sys".into(),
            messages: vec![
                crate::types::ProviderMessage::user("hi"),
                crate::types::ProviderMessage::assistant(
                    "calling",
                    None,
                    vec![crate::types::ToolCall {
                        id: "call_1".into(),
                        name: "read".into(),
                        arguments: "{}".into(),
                    }],
                ),
                crate::types::ProviderMessage::tool_result("call_1", "read", "ok"),
            ],
            tools: vec![crate::types::ToolSpec {
                name: "read".into(),
                description: "Read".into(),
                parameters: json!({"type": "object"}),
            }],
            max_tokens: Some(128),
            temperature: None,
            reasoning_effort: Some("high".into()),
        };
        let body = build_body(&req);
        assert_eq!(body["store"], false);
        assert_eq!(body["instructions"], "sys");
        assert_eq!(body["max_output_tokens"], 128);
        assert_eq!(body["reasoning"]["effort"], "high");
        assert_eq!(body["tools"][0]["name"], "read");
        // user, assistant text, function_call, function_call_output
        assert_eq!(body["input"].as_array().unwrap().len(), 4);
        assert_eq!(body["input"][2]["type"], "function_call");
        assert_eq!(body["input"][2]["call_id"], "call_1");
        assert_eq!(body["input"][3]["type"], "function_call_output");
    }

    #[test]
    fn parses_text_reasoning_function_call_deltas_and_completion() {
        let mut parser = ResponsesParser::new();
        let evs = parser
            .parse_data(r#"{"type":"response.output_text.delta","delta":"Hello"}"#)
            .unwrap();
        assert_eq!(evs, vec![StreamEvent::TextDelta("Hello".into())]);
        let evs = parser
            .parse_data(r#"{"type":"response.reasoning_summary_text.delta","delta":"plan"}"#)
            .unwrap();
        assert_eq!(evs, vec![StreamEvent::ReasoningDelta("plan".into())]);
        let evs = parser
            .parse_data(
                r#"{"type":"response.output_item.added","output_index":2,"item":{"type":"function_call","id":"fc_1","call_id":"call_9","name":"bash","arguments":""}}"#,
            )
            .unwrap();
        assert_eq!(
            evs,
            vec![StreamEvent::ToolCallDelta {
                index: 2,
                id: Some("call_9".into()),
                name: Some("bash".into()),
                arguments_delta: "".into()
            }]
        );
        let evs = parser
            .parse_data(
                r#"{"type":"response.function_call_arguments.delta","output_index":2,"item_id":"fc_1","delta":"{\"command\":\"ls\"}"}"#,
            )
            .unwrap();
        assert_eq!(
            evs,
            vec![StreamEvent::ToolCallDelta {
                index: 2,
                id: None,
                name: None,
                arguments_delta: "{\"command\":\"ls\"}".into()
            }]
        );
        let evs = parser
            .parse_data(
                r#"{"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":50,"output_tokens":10,"input_tokens_details":{"cached_tokens":20}}}}"#,
            )
            .unwrap();
        assert_eq!(
            evs,
            vec![
                StreamEvent::Usage(Usage {
                    input_tokens: 30,
                    output_tokens: 10,
                    cache_read_tokens: 20,
                    cache_write_tokens: 0
                }),
                StreamEvent::Finish {
                    reason: Some("stop".into())
                }
            ]
        );
    }

    #[test]
    fn failed_response_is_an_error() {
        let mut parser = ResponsesParser::new();
        let err = parser
            .parse_data(r#"{"type":"response.failed","response":{"error":{"message":"bad key"}}}"#)
            .unwrap_err();
        assert!(err.to_string().contains("bad key"));
    }
}
