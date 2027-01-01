//! Streaming integration tests for all four Go protocols against a local HTTP mock.

use futures_util::StreamExt;
use ocr_auth::AuthStore;
use ocr_config::{Config, Paths};
use ocr_provider::{
    fallback_go_catalog, ChatRequest, Model, ProviderClient, ProviderMessage, StreamEvent, ToolSpec, Usage,
};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Clone, Debug)]
struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Value,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

type Responder = Arc<dyn Fn(&Request) -> (u16, String, String, String) + Send + Sync>;

/// Mock HTTP server returning (status, reason, content-type, body) per request.
async fn server(responder: Responder) -> (String, Arc<Mutex<Vec<Request>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let cap = captured.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let cap = cap.clone();
            let responder = responder.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let header_end;
                loop {
                    let n = match stream.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = pos + 4;
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                let mut lines = head.lines();
                let mut parts = lines.next().unwrap_or_default().split_whitespace();
                let method = parts.next().unwrap_or_default().to_string();
                let path = parts.next().unwrap_or_default().to_string();
                let mut headers = Vec::new();
                let mut len = 0usize;
                for line in lines {
                    if let Some((k, v)) = line.split_once(':') {
                        let (k, v) = (k.trim().to_string(), v.trim().to_string());
                        if k.eq_ignore_ascii_case("content-length") {
                            len = v.parse().unwrap_or(0);
                        }
                        headers.push((k, v));
                    }
                }
                while buf.len() < header_end + len {
                    let n = match stream.read(&mut tmp).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&tmp[..n]);
                }
                let body = serde_json::from_slice(&buf[header_end..(header_end + len).min(buf.len())])
                    .unwrap_or(Value::Null);
                let request = Request {
                    method,
                    path,
                    headers,
                    body,
                };
                cap.lock().unwrap().push(request.clone());
                let (status, reason, content_type, body) = responder(&request);
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (format!("http://{addr}"), captured)
}

async fn client(server: &str) -> ProviderClient {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.keep();
    let paths = Paths {
        root: root.clone(),
        config_dir: root.join("config"),
        data_dir: root.join("data"),
        cache_dir: root.join("cache"),
        legacy_config_dir: None,
        isolated: true,
    };
    let mut store = AuthStore::load(paths.auth_file()).unwrap();
    store
        .set_api_key("opencode", "test-go-key", Some(server))
        .unwrap();
    ProviderClient::new(
        ocr_auth::build_http_client(),
        Arc::new(tokio::sync::Mutex::new(store)),
        Arc::new(Config::default()),
        paths,
    )
    .with_go_base(server)
    .with_max_retries(2)
}

fn model(server: &str, id: &str) -> Model {
    fallback_go_catalog(server)
        .into_iter()
        .find(|m| m.id == id)
        .unwrap()
}

fn request(model: Model) -> ChatRequest {
    ChatRequest {
        model,
        session_id: "ses_stable_123".into(),
        system: "You are ocr.".into(),
        messages: vec![ProviderMessage::user("hello")],
        tools: vec![ToolSpec {
            name: "read".into(),
            description: "Read a file".into(),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}),
        }],
        max_tokens: Some(512),
        temperature: None,
        reasoning_effort: None,
    }
}

fn sse(events: &[&str]) -> String {
    events.iter().map(|data| format!("data: {data}\n\n")).collect()
}

#[tokio::test]
async fn chat_completions_streams_text_reasoning_tool_calls_and_headers() {
    let (base, captured) = server(Arc::new(|req| {
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/openai/v1/chat/completions");
        assert_eq!(req.header("authorization"), Some("Bearer test-go-key"));
        assert_eq!(req.header("x-opencode-session"), Some("ses_stable_123"));
        assert_eq!(req.header("x-opencode-session-id"), Some("ses_stable_123"));
        assert_eq!(req.body["model"], "deepseek-v4.1-flash");
        assert_eq!(req.body["stream"], true);
        assert_eq!(req.body["messages"][0]["role"], "system");
        assert_eq!(req.body["tools"][0]["function"]["name"], "read");
        let body = sse(&[
            r#"{"choices":[{"delta":{"reasoning_content":"think","content":"Hel"}}]}"#,
            r#"{"choices":[{"delta":{"content":"lo"}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read","arguments":"{\"path\":\"a\"}"}}]},"finish_reason":"tool_calls"}]}"#,
            r#"{"usage":{"prompt_tokens":10,"completion_tokens":5,"prompt_tokens_details":{"cached_tokens":2}}}"#,
            "[DONE]",
        ]);
        (200, "OK".into(), "text/event-stream".into(), body)
    }))
    .await;
    let client = client(&base).await;
    let mut stream = client
        .stream(request(model(&base, "deepseek-v4.1-flash")))
        .await
        .unwrap();
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event.unwrap());
    }
    assert!(events.contains(&StreamEvent::TextDelta("Hel".into())));
    assert!(events.contains(&StreamEvent::TextDelta("lo".into())));
    assert!(events.contains(&StreamEvent::ReasoningDelta("think".into())));
    assert!(events.contains(&StreamEvent::ToolCallDelta {
        index: 0,
        id: Some("call_1".into()),
        name: Some("read".into()),
        arguments_delta: "{\"path\":\"a\"}".into()
    }));
    assert!(events.contains(&StreamEvent::Usage(Usage {
        input_tokens: 8,
        output_tokens: 5,
        cache_read_tokens: 2,
        cache_write_tokens: 0
    })));
    assert!(events.contains(&StreamEvent::Finish {
        reason: Some("tool_calls".into())
    }));
    assert_eq!(captured.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn responses_streams_text_and_function_calls() {
    let (base, captured) = server(Arc::new(|req| {
        assert_eq!(req.path, "/openai/v1/responses");
        assert_eq!(req.body["model"], "grok-4.7");
        assert_eq!(req.body["store"], false);
        assert_eq!(req.body["tools"][0]["name"], "read");
        assert_eq!(req.header("x-session-affinity"), Some("ses_stable_123"));
        let body = sse(&[
            r#"{"type":"response.reasoning_summary_text.delta","delta":"plan"}"#,
            r#"{"type":"response.output_text.delta","delta":"Hi"}"#,
            r#"{"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","id":"fc_1","call_id":"call_r","name":"read","arguments":""}}"#,
            r#"{"type":"response.function_call_arguments.delta","output_index":1,"item_id":"fc_1","delta":"{\"path\":\"x\"}"}"#,
            r#"{"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":20,"output_tokens":7,"input_tokens_details":{"cached_tokens":5}}}}"#,
        ]);
        (200, "OK".into(), "text/event-stream".into(), body)
    }))
    .await;
    let client = client(&base).await;
    let mut stream = client.stream(request(model(&base, "grok-4.7"))).await.unwrap();
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event.unwrap());
    }
    assert!(events.contains(&StreamEvent::ReasoningDelta("plan".into())));
    assert!(events.contains(&StreamEvent::TextDelta("Hi".into())));
    assert!(events.contains(&StreamEvent::ToolCallDelta {
        index: 1,
        id: Some("call_r".into()),
        name: Some("read".into()),
        arguments_delta: "".into()
    }));
    assert!(events.contains(&StreamEvent::ToolCallDelta {
        index: 1,
        id: None,
        name: None,
        arguments_delta: "{\"path\":\"x\"}".into()
    }));
    assert!(events.contains(&StreamEvent::Finish {
        reason: Some("stop".into())
    }));
    assert_eq!(captured.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn messages_streams_tool_use_and_thinking() {
    let (base, captured) = server(Arc::new(|req| {
        assert_eq!(req.path, "/anthropic/v1/messages");
        assert_eq!(req.body["model"], "claude-haiku-5-5");
        assert_eq!(req.body["stream"], true);
        assert_eq!(req.header("authorization"), Some("Bearer test-go-key"));
        assert_eq!(req.header("anthropic-version"), Some("2023-06-01"));
        assert_eq!(req.body["tools"][0]["input_schema"]["type"], "object");
        let body = sse(&[
            r#"{"type":"message_start","message":{"usage":{"input_tokens":30,"cache_read_input_tokens":10,"output_tokens":1}}}"#,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hmm"}}"#,
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Aye"}}"#,
            r#"{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_1","name":"read","input":{}}}"#,
            r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"z\"}"}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":12}}"#,
            r#"{"type":"message_stop"}"#,
        ]);
        (200, "OK".into(), "text/event-stream".into(), body)
    }))
    .await;
    let client = client(&base).await;
    let mut stream = client
        .stream(request(model(&base, "claude-haiku-5-5")))
        .await
        .unwrap();
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event.unwrap());
    }
    assert!(events.contains(&StreamEvent::ReasoningDelta("hmm".into())));
    assert!(events.contains(&StreamEvent::TextDelta("Aye".into())));
    assert!(events.contains(&StreamEvent::ToolCallDelta {
        index: 2,
        id: Some("toolu_1".into()),
        name: Some("read".into()),
        arguments_delta: "".into()
    }));
    assert!(events.contains(&StreamEvent::ToolCallDelta {
        index: 2,
        id: None,
        name: None,
        arguments_delta: "{\"path\":\"z\"}".into()
    }));
    assert!(events.contains(&StreamEvent::Usage(Usage {
        input_tokens: 30,
        output_tokens: 12,
        cache_read_tokens: 10,
        cache_write_tokens: 0
    })));
    assert!(events.contains(&StreamEvent::Finish {
        reason: Some("tool_use".into())
    }));
    assert_eq!(captured.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn gemini_streams_text_thoughts_and_function_call() {
    let (base, captured) = server(Arc::new(|req| {
        assert_eq!(
            req.path,
            "/google/v1beta/models/gemini-4-argon:streamGenerateContent?alt=sse"
        );
        assert_eq!(req.header("authorization"), Some("Bearer test-go-key"));
        assert_eq!(req.body["system_instruction"]["parts"][0]["text"], "You are ocr.");
        assert_eq!(req.body["tools"][0]["functionDeclarations"][0]["name"], "read");
        let body = sse(&[
            r#"{"candidates":[{"content":{"parts":[{"text":"deep","thought":true},{"text":"Hi"}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"read","args":{"path":"g"}}}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":30,"candidatesTokenCount":4,"cachedContentTokenCount":10}}"#,
        ]);
        (200, "OK".into(), "text/event-stream".into(), body)
    }))
    .await;
    let client = client(&base).await;
    let mut stream = client
        .stream(request(model(&base, "gemini-4-argon")))
        .await
        .unwrap();
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event.unwrap());
    }
    assert!(events.contains(&StreamEvent::ReasoningDelta("deep".into())));
    assert!(events.contains(&StreamEvent::TextDelta("Hi".into())));
    assert!(events.contains(&StreamEvent::ToolCallDelta {
        index: 0,
        id: Some("call_gemini_0".into()),
        name: Some("read".into()),
        arguments_delta: "{\"path\":\"g\"}".into()
    }));
    assert!(events.contains(&StreamEvent::Finish {
        reason: Some("stop".into())
    }));
    assert_eq!(captured.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn retries_transient_status_before_streaming_and_reports_errors() {
    // The unauthenticated half of this test must not pick up a developer's
    // ambient OPENCODE_API_KEY (it would never reach the "not connected" error).
    let saved: Vec<(&str, Option<String>)> = ["OCR_API_KEY", "OPENCODE_API_KEY"]
        .into_iter()
        .map(|name| (name, std::env::var(name).ok()))
        .collect();
    for (name, _) in &saved {
        std::env::remove_var(name);
    }
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_handler = attempts.clone();
    let (base, captured) = server(Arc::new(move |_req| {
        let n = attempts_handler.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            return (
                429,
                "Too Many Requests".into(),
                "application/json".into(),
                r#"{"error":{"message":"slow down"}}"#.into(),
            );
        }
        let body = sse(&[
            r#"{"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]}"#,
            "[DONE]",
        ]);
        (200, "OK".into(), "text/event-stream".into(), body)
    }))
    .await;
    let client = client(&base).await;
    let mut model = model(&base, "deepseek-v4.1-flash");
    model.base_url = format!("{base}/openai/v1");
    let mut stream = client.stream(request(model.clone())).await.unwrap();
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event.unwrap());
    }
    assert!(events.contains(&StreamEvent::TextDelta("ok".into())));
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(captured.lock().unwrap().len(), 2);
    // Auth failures are surfaced with the Go login hint, not retried.
    let (empty_base, _) = server(Arc::new(|_| {
        (500, "ERR".into(), "application/json".into(), "{}".into())
    }))
    .await;
    let unauth = ProviderClient::new(
        ocr_auth::build_http_client(),
        Arc::new(tokio::sync::Mutex::new(
            AuthStore::load(tempfile::tempdir().unwrap().path().join("auth.json")).unwrap(),
        )),
        Arc::new(Config::default()),
        Paths {
            root: "/tmp/ocr-provider-test".into(),
            config_dir: "/tmp/ocr-provider-test/config".into(),
            data_dir: "/tmp/ocr-provider-test/data".into(),
            cache_dir: "/tmp/ocr-provider-test/cache".into(),
            legacy_config_dir: None,
            isolated: true,
        },
    )
    .with_go_base(&empty_base);
    let err = unauth
        .stream(request(model.clone()))
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(err.contains("ocr auth login opencode"), "{err}");
    for (name, value) in saved {
        match value {
            Some(value) => std::env::set_var(name, value),
            None => std::env::remove_var(name),
        }
    }
}
