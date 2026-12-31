//! Anthropic Messages request building and streaming parser.
//!
//! Used by Go `messages` models (Claude, MiniMax, Qwen) and direct Anthropic.

use crate::types::{ChatRequest, Role, StreamEvent, Usage};
use crate::ProviderError;
use serde_json::{json, Map, Value};

/// Build a streaming Anthropic Messages request body.
pub fn build_body(req: &ChatRequest) -> Value {
    let mut messages: Vec<Value> = Vec::new();
    let mut index = 0usize;
    while index < req.messages.len() {
        let message = &req.messages[index];
        match message.role {
            Role::User => {
                messages.push(json!({
                    "role": "user",
                    "content": [{"type": "text", "text": message.text}]
                }));
                index += 1;
            }
            Role::Assistant => {
                let mut blocks: Vec<Value> = Vec::new();
                if !message.text.is_empty() {
                    blocks.push(json!({"type": "text", "text": message.text}));
                }
                for call in &message.tool_calls {
                    let input: Value = serde_json::from_str(&call.arguments).unwrap_or_else(|_| json!({}));
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": call.id,
                        "name": call.name,
                        "input": input
                    }));
                }
                if blocks.is_empty() {
                    blocks.push(json!({"type": "text", "text": ""}));
                }
                messages.push(json!({"role": "assistant", "content": blocks}));
                index += 1;
            }
            Role::Tool => {
                // Anthropic expects tool_result blocks inside a user turn; merge consecutive results.
                let mut blocks: Vec<Value> = Vec::new();
                while index < req.messages.len() && req.messages[index].role == Role::Tool {
                    let tool = &req.messages[index];
                    blocks.push(json!({
                        "type": "tool_result",
                        "tool_use_id": tool.tool_call_id.clone().unwrap_or_default(),
                        "content": tool.text
                    }));
                    index += 1;
                }
                messages.push(json!({"role": "user", "content": blocks}));
            }
        }
    }

    let mut body = Map::new();
    body.insert("model".into(), json!(req.model.id));
    // max_tokens is mandatory for Messages; keep a sane default below the model's output cap.
    let max_tokens = req
        .max_tokens
        .map(u64::from)
        .unwrap_or_else(|| req.model.output_limit.clamp(1024, 16_384));
    body.insert("max_tokens".into(), json!(max_tokens));
    if !req.system.trim().is_empty() {
        body.insert("system".into(), json!(req.system));
    }
    body.insert("messages".into(), Value::Array(messages));
    body.insert("stream".into(), json!(true));
    if !req.tools.is_empty() {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "input_schema": tool.parameters,
                })
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }
    if let Some(temperature) = req.temperature {
        body.insert("temperature".into(), json!(temperature));
    }
    Value::Object(body)
}

/// Streaming parser for Messages SSE events.
#[derive(Debug, Default)]
pub struct MessagesParser {
    usage: Usage,
    has_usage: bool,
    finished: bool,
}

impl MessagesParser {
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
            .map_err(|e| ProviderError::Stream(format!("messages chunk JSON: {e}")))?;
        let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
        let mut events = Vec::new();
        match kind {
            "message_start" => {
                if let Some(usage) = value.pointer("/message/usage") {
                    self.merge_usage(usage, false);
                }
            }
            "content_block_start" => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if let Some(block) = value.get("content_block") {
                    match block.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(text) = block
                                .get("text")
                                .and_then(Value::as_str)
                                .filter(|t| !t.is_empty())
                            {
                                events.push(StreamEvent::TextDelta(text.to_string()));
                            }
                        }
                        Some("thinking") => {
                            if let Some(text) = block
                                .get("thinking")
                                .and_then(Value::as_str)
                                .filter(|t| !t.is_empty())
                            {
                                events.push(StreamEvent::ReasoningDelta(text.to_string()));
                            }
                        }
                        Some("tool_use") => {
                            events.push(StreamEvent::ToolCallDelta {
                                index,
                                id: block.get("id").and_then(Value::as_str).map(str::to_string),
                                name: block.get("name").and_then(Value::as_str).map(str::to_string),
                                arguments_delta: String::new(),
                            });
                        }
                        _ => {}
                    }
                }
            }
            "content_block_delta" => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if let Some(delta) = value.get("delta") {
                    match delta.get("type").and_then(Value::as_str) {
                        Some("text_delta") => {
                            if let Some(text) = delta
                                .get("text")
                                .and_then(Value::as_str)
                                .filter(|t| !t.is_empty())
                            {
                                events.push(StreamEvent::TextDelta(text.to_string()));
                            }
                        }
                        Some("thinking_delta") => {
                            if let Some(text) = delta
                                .get("thinking")
                                .and_then(Value::as_str)
                                .filter(|t| !t.is_empty())
                            {
                                events.push(StreamEvent::ReasoningDelta(text.to_string()));
                            }
                        }
                        Some("input_json_delta") => {
                            let partial = delta
                                .get("partial_json")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            events.push(StreamEvent::ToolCallDelta {
                                index,
                                id: None,
                                name: None,
                                arguments_delta: partial,
                            });
                        }
                        _ => {}
                    }
                }
            }
            "message_delta" => {
                if let Some(usage) = value.get("usage") {
                    self.merge_usage(usage, true);
                }
                let reason = value
                    .pointer("/delta/stop_reason")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if !self.finished {
                    self.finished = true;
                    events.push(StreamEvent::Finish { reason });
                }
            }
            "message_stop" => {
                if self.has_usage {
                    events.push(StreamEvent::Usage(self.usage.clone()));
                }
                if !self.finished {
                    self.finished = true;
                    events.push(StreamEvent::Finish { reason: None });
                }
            }
            "error" => {
                let message = value
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("messages stream error");
                return Err(ProviderError::Stream(message.to_string()));
            }
            _ => {}
        }
        Ok(events)
    }

    fn merge_usage(&mut self, usage: &Value, output_only: bool) {
        self.has_usage = true;
        if !output_only {
            if let Some(input) = usage.get("input_tokens").and_then(Value::as_u64) {
                self.usage.input_tokens = input;
            }
            if let Some(cache_read) = usage.get("cache_read_input_tokens").and_then(Value::as_u64) {
                self.usage.cache_read_tokens = cache_read;
            }
            if let Some(cache_write) = usage.get("cache_creation_input_tokens").and_then(Value::as_u64) {
                self.usage.cache_write_tokens = cache_write;
            }
        }
        if let Some(output) = usage.get("output_tokens").and_then(Value::as_u64) {
            self.usage.output_tokens = output;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Model, Protocol, ProviderMessage, ToolCall, ToolSpec};

    fn model() -> Model {
        Model {
            provider: "opencode-go".into(),
            id: "claude-haiku-5-5".into(),
            name: "Claude".into(),
            protocol: Protocol::Messages,
            base_url: "http://x/anthropic/v1".into(),
            context_limit: 200_000,
            output_limit: 64_000,
            tools: true,
            reasoning: true,
            reasoning_efforts: vec![],
            input_modalities: vec![],
            cost_input: None,
            cost_output: None,
            cost_cache_read: None,
        }
    }

    #[test]
    fn merges_consecutive_tool_results_and_tool_use() {
        let req = ChatRequest {
            model: model(),
            session_id: "ses_m".into(),
            system: "sys".into(),
            messages: vec![
                ProviderMessage::user("go"),
                ProviderMessage::assistant(
                    "working",
                    None,
                    vec![
                        ToolCall {
                            id: "toolu_1".into(),
                            name: "read".into(),
                            arguments: "{\"path\":\"a\"}".into(),
                        },
                        ToolCall {
                            id: "toolu_2".into(),
                            name: "grep".into(),
                            arguments: "{\"pattern\":\"x\"}".into(),
                        },
                    ],
                ),
                ProviderMessage::tool_result("toolu_1", "read", "A"),
                ProviderMessage::tool_result("toolu_2", "grep", "B"),
            ],
            tools: vec![ToolSpec {
                name: "read".into(),
                description: "Read".into(),
                parameters: json!({"type": "object"}),
            }],
            max_tokens: None,
            temperature: None,
            reasoning_effort: None,
        };
        let body = build_body(&req);
        assert_eq!(body["system"], "sys");
        assert_eq!(body["stream"], true);
        assert_eq!(body["max_tokens"], 16384);
        assert_eq!(body["messages"][1]["content"][1]["type"], "tool_use");
        assert_eq!(body["messages"][1]["content"][1]["input"]["path"], "a");
        // Two tool results are merged into a single user turn.
        assert_eq!(body["messages"].as_array().unwrap().len(), 3);
        assert_eq!(body["messages"][2]["content"].as_array().unwrap().len(), 2);
        assert_eq!(body["messages"][2]["content"][0]["tool_use_id"], "toolu_1");
        assert_eq!(body["tools"][0]["input_schema"]["type"], "object");
    }

    #[test]
    fn parses_thinking_text_tool_use_and_usage() {
        let mut parser = MessagesParser::new();
        assert!(parser
            .parse_data(
                r#"{"type":"message_start","message":{"usage":{"input_tokens":100,"cache_read_input_tokens":30,"cache_creation_input_tokens":5,"output_tokens":1}}}"#
            )
            .unwrap()
            .is_empty());
        let evs = parser
            .parse_data(r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#)
            .unwrap();
        assert!(evs.is_empty());
        let evs = parser
            .parse_data(r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hmm"}}"#)
            .unwrap();
        assert_eq!(evs, vec![StreamEvent::ReasoningDelta("hmm".into())]);
        let evs = parser
            .parse_data(
                r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Hi"}}"#,
            )
            .unwrap();
        assert_eq!(evs, vec![StreamEvent::TextDelta("Hi".into())]);
        let evs = parser
            .parse_data(
                r#"{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_9","name":"bash","input":{}}}"#,
            )
            .unwrap();
        assert_eq!(
            evs,
            vec![StreamEvent::ToolCallDelta {
                index: 2,
                id: Some("toolu_9".into()),
                name: Some("bash".into()),
                arguments_delta: "".into()
            }]
        );
        let evs = parser
            .parse_data(r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"cmd\":"}}"#)
            .unwrap();
        assert_eq!(
            evs,
            vec![StreamEvent::ToolCallDelta {
                index: 2,
                id: None,
                name: None,
                arguments_delta: "{\"cmd\":".into()
            }]
        );
        let evs = parser
            .parse_data(
                r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":42}}"#,
            )
            .unwrap();
        assert_eq!(
            evs,
            vec![StreamEvent::Finish {
                reason: Some("tool_use".into())
            }]
        );
        let evs = parser.parse_data(r#"{"type":"message_stop"}"#).unwrap();
        assert_eq!(
            evs,
            vec![StreamEvent::Usage(Usage {
                input_tokens: 100,
                output_tokens: 42,
                cache_read_tokens: 30,
                cache_write_tokens: 5
            })]
        );
    }

    #[test]
    fn error_event_becomes_error() {
        let mut parser = MessagesParser::new();
        let err = parser
            .parse_data(r#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#)
            .unwrap_err();
        assert!(err.to_string().contains("busy"));
    }
}
