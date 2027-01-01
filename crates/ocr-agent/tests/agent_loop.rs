//! End-to-end agent loop tests against a local mock OpenCode Go server.

use ocr_agent::{AgentEvent, AgentRuntime, RunOptions};
use ocr_auth::{build_http_client, AuthStore};
use ocr_config::{Config, Paths};
use ocr_memory::RememberInput;
use ocr_tools::{Approver, AutoApprover, DenyApprover, PermissionDecision, PermissionRequest};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, Mutex};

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

type Responder = Arc<dyn Fn(&Request) -> (u16, String, String) + Send + Sync>;

async fn mock_go(responder: Responder) -> (String, Arc<StdMutex<Vec<Request>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(StdMutex::new(Vec::new()));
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
                let (status, content_type, response_body) = responder(&request);
                let response = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                    response_body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (format!("http://{addr}"), captured)
}

fn models_response() -> (u16, String, String) {
    let body = json!({
        "object": "list",
        "data": [{
            "id": "deepseek-v4.1-flash",
            "name": "DeepSeek V4.1 Flash",
            "recommended_api": "chat-completions",
            "api": {"chat-completions": {"base_url": "https://ignored/openai/v1"}},
            "limit": {"context": 100000, "output": 10000},
            "capabilities": {"tools": {"supported": true}, "reasoning": {"supported": true, "effort": ["low", "high"]}}
        }]
    });
    (200, "application/json".into(), body.to_string())
}

fn sse(lines: &[&str]) -> (u16, String, String) {
    let body: String = lines.iter().map(|line| format!("data: {line}\n\n")).collect();
    (200, "text/event-stream".into(), body)
}

fn tool_call_chunk(id: &str, name: &str, arguments: &str) -> String {
    json!({
        "choices": [{
            "delta": {"tool_calls": [{"index": 0, "id": id, "function": {"name": name, "arguments": arguments}}]},
            "finish_reason": "tool_calls"
        }],
        "usage": {"prompt_tokens": 100, "completion_tokens": 10}
    })
    .to_string()
}

fn text_chunk(text: &str) -> String {
    json!({
        "choices": [{"delta": {"content": text}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 120, "completion_tokens": 5}
    })
    .to_string()
}

async fn runtime(server: &str, auto_agent: &str) -> (tempfile::TempDir, AgentRuntime) {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let paths = Paths {
        root: temp.path().join("home"),
        config_dir: temp.path().join("home/config"),
        data_dir: temp.path().join("home/data"),
        cache_dir: temp.path().join("home/cache"),
        legacy_config_dir: None,
        isolated: true,
    };
    let config = Config {
        default_agent: auto_agent.to_string(),
        ..Default::default()
    };
    let mut store = AuthStore::load(paths.auth_file()).unwrap();
    store
        .set_api_key("opencode", "test-go-token", Some(server))
        .unwrap();
    let runtime = AgentRuntime::new(
        &workspace,
        config,
        paths,
        Arc::new(Mutex::new(store)),
        build_http_client(),
    )
    .unwrap()
    .with_go_base(server)
    .with_max_retries(1);
    (temp, runtime)
}

async fn drain(mut rx: mpsc::UnboundedReceiver<AgentEvent>) -> Vec<AgentEvent> {
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    events
}

#[tokio::test]
async fn autopilot_streams_runs_write_tool_replays_result_and_persists_session() {
    let chat_calls = Arc::new(AtomicUsize::new(0));
    let calls = chat_calls.clone();
    let (server, captured) = mock_go(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/models") => models_response(),
            ("POST", "/openai/v1/chat/completions") => {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    let args = r#"{"path":"hello.txt","content":"hi from the agent"}"#;
                    sse(&[&tool_call_chunk("call_write_1", "write", args), "[DONE]"])
                } else {
                    sse(&[&text_chunk("Done, Cody Reichenbach."), "[DONE]"])
                }
            }
            _ => (404, "application/json".into(), "{}".into()),
        }
    }))
    .await;
    let (_temp, rt) = runtime(&server, "autopilot").await;

    // Seed a pinned memory; every model call must carry it in the injected digest.
    {
        let memory_arc = rt.memory();
        let mut memory = memory_arc.lock().await;
        memory
            .remember(RememberInput {
                content: "Cody Reichenbach requires every agent to use the memory tool".into(),
                kind: Some("preference".into()),
                pinned: Some(true),
                importance: Some(5),
                ..Default::default()
            })
            .unwrap();
    }

    let mut session = rt.create_session("", None).unwrap();
    assert_eq!(session.meta.agent.as_deref(), Some("autopilot"));
    let (tx, rx) = mpsc::unbounded_channel();
    // DenyApprover proves autopilot auto-approves `ask` tools; explicit deny rules still win.
    let outcome = rt
        .run_turn(
            &mut session,
            "Create hello.txt",
            RunOptions::default(),
            Arc::new(DenyApprover),
            tx,
        )
        .await
        .unwrap();
    assert_eq!(outcome.text, "Done, Cody Reichenbach.");
    assert_eq!(outcome.steps, 2);
    assert_eq!(outcome.tool_calls, 1);
    assert_eq!(outcome.usage.input_tokens, 220);
    assert_eq!(outcome.usage.output_tokens, 15);
    assert_eq!(
        std::fs::read_to_string(rt.workspace().join("hello.txt")).unwrap(),
        "hi from the agent"
    );

    let events = drain(rx).await;
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::TextDelta(t) if t == "Done, Cody Reichenbach.")));
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::ToolStart { name, .. } if name == "write")));
    assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolEnd { name, output, is_error: false, .. } if name == "write" && output.contains("Created hello.txt"))));
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::Usage(u) if u.input_tokens == 220)));
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::StepFinished { step: 1, .. })));
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::TurnFinished { .. })));

    // Session persisted all steps: user, assistant(tool call), assistant(final answer).
    let loaded = rt.load_session(&session.meta.id).unwrap();
    assert_eq!(loaded.meta.title, "Create hello.txt");
    assert_eq!(loaded.messages.len(), 3);
    assert_eq!(loaded.messages[1].tools().count(), 1);
    assert_eq!(loaded.messages[2].text(), "Done, Cody Reichenbach.");
    assert_eq!(loaded.meta.tokens.input_tokens, 220);
    assert_eq!(loaded.meta.tokens.output_tokens, 15);
    assert_eq!(loaded.meta.message_count, 3);

    let requests: Vec<Request> = captured
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.path == "/openai/v1/chat/completions")
        .cloned()
        .collect();
    assert_eq!(requests.len(), 2);
    // Stable session headers and auth on both calls.
    for request in &requests {
        assert_eq!(request.header("authorization"), Some("Bearer test-go-token"));
        assert_eq!(
            request.header("x-opencode-session"),
            Some(session.meta.id.as_str())
        );
        assert_eq!(
            request.header("x-opencode-session-id"),
            Some(session.meta.id.as_str())
        );
    }
    let first = &requests[0].body;
    let system = first["messages"][0]["content"].as_str().unwrap();
    assert!(
        system.contains("Always address the person you are helping as Cody Reichenbach"),
        "{system}"
    );
    assert!(system.contains("MUST use the `memory` tool"), "{system}");
    assert!(system.contains("<context key=\"ocr-memory\""), "{system}");
    assert!(
        system.contains("Cody Reichenbach requires every agent to use the memory tool"),
        "{system}"
    );
    let tool_names: Vec<&str> = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t.pointer("/function/name").and_then(Value::as_str))
        .collect();
    for required in [
        "memory",
        "lifecycle",
        "read",
        "write",
        "edit",
        "shell",
        "glob",
        "grep",
        "list",
        "todowrite",
        "webfetch",
    ] {
        assert!(
            tool_names.contains(&required),
            "missing tool {required} in {tool_names:?}"
        );
    }
    assert_eq!(first["messages"][1]["content"], "Create hello.txt");
    // Second call includes the assistant tool call and its result.
    let second_messages = requests[1].body["messages"].as_array().unwrap();
    let tool_message = second_messages
        .iter()
        .find(|m| m["role"] == "tool")
        .expect("tool result message");
    assert_eq!(tool_message["tool_call_id"], "call_write_1");
    assert!(tool_message["content"]
        .as_str()
        .unwrap()
        .contains("Created hello.txt"));
}

#[tokio::test]
async fn read_only_explore_agent_still_gets_memory_tool_and_can_remember() {
    let chat_calls = Arc::new(AtomicUsize::new(0));
    let calls = chat_calls.clone();
    let (server, captured) = mock_go(Arc::new(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/v1/models") => models_response(),
        ("POST", "/openai/v1/chat/completions") => {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                let args = r#"{"action":"remember","kind":"fact","content":"Explore agents must record findings in memory","pinned":true}"#;
                sse(&[&tool_call_chunk("call_mem_1", "memory", args), "[DONE]"])
            } else {
                sse(&[&text_chunk("Remembered, Cody Reichenbach."), "[DONE]"])
            }
        }
        _ => (404, "application/json".into(), "{}".into()),
    }))
    .await;
    let (_temp, rt) = runtime(&server, "explore").await;
    let mut session = rt.create_session("explore", None).unwrap();
    let (tx, _rx) = mpsc::unbounded_channel();
    // Explore is read-only and does NOT auto-approve, but memory rules default to allow.
    let outcome = rt
        .run_turn(
            &mut session,
            "Remember this finding",
            RunOptions {
                agent: "explore".into(),
                ..Default::default()
            },
            Arc::new(DenyApprover),
            tx,
        )
        .await
        .unwrap();
    assert_eq!(outcome.tool_calls, 1);
    assert!(outcome.text.contains("Remembered"));

    let requests: Vec<Request> = captured
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.path == "/openai/v1/chat/completions")
        .cloned()
        .collect();
    let tool_names: Vec<&str> = requests[0].body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t.pointer("/function/name").and_then(Value::as_str))
        .collect();
    assert!(
        tool_names.contains(&"memory"),
        "memory must always be offered: {tool_names:?}"
    );
    assert!(tool_names.contains(&"read"));
    assert!(
        !tool_names.contains(&"write"),
        "explore must remain read-only: {tool_names:?}"
    );
    assert!(!tool_names.contains(&"shell") && !tool_names.contains(&"bash"));
    // The second call sees the memory tool result.
    let second = requests[1].body["messages"].as_array().unwrap();
    let tool_msg = second.iter().find(|m| m["role"] == "tool").unwrap();
    assert!(tool_msg["content"].as_str().unwrap().contains("Remembered"));

    // Memory actually persisted and is pinned.
    let memory_arc = rt.memory();
    let mut memory = memory_arc.lock().await;
    let hits = memory
        .search(&ocr_memory::SearchInput {
            query: Some("explore agents findings".into()),
            pinned: Some(true),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].content.contains("Explore agents must record findings"));
}

#[derive(Default)]
struct RecordingApprover {
    seen: StdMutex<Vec<PermissionRequest>>,
    allow: bool,
}

#[async_trait::async_trait]
impl Approver for RecordingApprover {
    async fn approve(&self, request: &PermissionRequest) -> PermissionDecision {
        self.seen.lock().unwrap().push(request.clone());
        if self.allow {
            PermissionDecision::Allow
        } else {
            PermissionDecision::Deny
        }
    }
}

#[tokio::test]
async fn build_agent_asks_permission_and_denial_is_fed_back_to_model() {
    let chat_calls = Arc::new(AtomicUsize::new(0));
    let calls = chat_calls.clone();
    let (server, captured) = mock_go(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/models") => models_response(),
            ("POST", "/openai/v1/chat/completions") => {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    sse(&[
                        &tool_call_chunk("call_bash_1", "shell", r#"{"command":"touch should_not_exist"}"#),
                        "[DONE]",
                    ])
                } else {
                    sse(&[&text_chunk("Understood, the command was denied."), "[DONE]"])
                }
            }
            _ => (404, "application/json".into(), "{}".into()),
        }
    }))
    .await;
    let (_temp, rt) = runtime(&server, "build").await;
    let mut session = rt.create_session("build", None).unwrap();
    let approver = Arc::new(RecordingApprover {
        seen: StdMutex::new(Vec::new()),
        allow: false,
    });
    let (tx, _rx) = mpsc::unbounded_channel();
    let outcome = rt
        .run_turn(
            &mut session,
            "Run a shell command",
            RunOptions {
                agent: "build".into(),
                ..Default::default()
            },
            approver.clone(),
            tx,
        )
        .await
        .unwrap();
    assert!(outcome.text.contains("denied"));
    let seen = approver.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].tool, "shell");
    assert_eq!(seen[0].target, "touch should_not_exist");
    assert!(!rt.workspace().join("should_not_exist").exists());
    let requests: Vec<Request> = captured
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.path == "/openai/v1/chat/completions")
        .cloned()
        .collect();
    let second = requests[1].body["messages"].as_array().unwrap();
    let tool_msg = second.iter().find(|m| m["role"] == "tool").unwrap();
    assert!(
        tool_msg["content"]
            .as_str()
            .unwrap()
            .contains("permission denied by user"),
        "{tool_msg}"
    );
    // The session kept the failed tool part for transparency.
    let loaded = rt.load_session(&session.meta.id).unwrap();
    let (_, name, _, output, error) = loaded.messages[1].tools().next().unwrap();
    assert_eq!(name, "shell");
    assert!(output.is_none());
    assert!(error.unwrap().contains("permission denied"));
}

#[tokio::test]
async fn explicit_deny_rule_beats_autopilot_and_step_limit_wraps_up_without_tools() {
    let chat_calls = Arc::new(AtomicUsize::new(0));
    let calls = chat_calls.clone();
    let (server, captured) = mock_go(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/models") => models_response(),
            ("POST", "/openai/v1/chat/completions") => {
                // If tools were withheld (null/absent in JSON), this is the forced wrap-up request.
                if req.body["tools"].as_array().map(|a| a.is_empty()).unwrap_or(true) {
                    return sse(&[
                        &text_chunk("Step limit reached; here is what I finished and what remains."),
                        "[DONE]",
                    ]);
                }
                calls.fetch_add(1, Ordering::SeqCst);
                sse(&[
                    &tool_call_chunk("c", "shell", r#"{"command":"echo hi"}"#),
                    "[DONE]",
                ])
            }
            _ => (404, "application/json".into(), "{}".into()),
        }
    }))
    .await;
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let paths = Paths {
        root: temp.path().join("home"),
        config_dir: temp.path().join("home/config"),
        data_dir: temp.path().join("home/data"),
        cache_dir: temp.path().join("home/cache"),
        legacy_config_dir: None,
        isolated: true,
    };
    // Explicit deny must survive autopilot's auto-approve and step-limit wrap-up.
    let mut rules = std::collections::BTreeMap::new();
    rules.insert(
        "shell".to_string(),
        ocr_config::PermissionRule::Action(ocr_config::PermissionAction::Deny),
    );
    let config = Config {
        permission: ocr_config::PermissionConfig { rules },
        ..Default::default()
    };
    let mut store = AuthStore::load(paths.auth_file()).unwrap();
    store
        .set_api_key("opencode", "test-go-token", Some(&server))
        .unwrap();
    let rt = AgentRuntime::new(
        &workspace,
        config,
        paths,
        Arc::new(Mutex::new(store)),
        build_http_client(),
    )
    .unwrap()
    .with_go_base(&server);
    let mut session = rt.create_session("autopilot", None).unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let outcome = rt
        .run_turn(
            &mut session,
            "keep going until step limit",
            RunOptions {
                max_steps: Some(2),
                ..Default::default()
            },
            Arc::new(AutoApprover),
            tx,
        )
        .await
        .expect("step limit must produce a final answer, not an error");
    assert!(
        outcome
            .text
            .contains("Step limit reached; here is what I finished"),
        "{}",
        outcome.text
    );
    assert_eq!(outcome.tool_calls, 2);
    assert_eq!(outcome.steps, 3, "2 tool steps + 1 forced wrap-up step");
    let chat: Vec<Request> = captured
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.path == "/openai/v1/chat/completions")
        .cloned()
        .collect();
    assert_eq!(chat.len(), 3, "two tool calls then a tool-free wrap-up request");
    assert_eq!(chat_calls.load(Ordering::SeqCst), 2);
    // Wrap-up request offers zero tools and instructs the model to summarize.
    assert!(
        chat[2].body["tools"].is_null(),
        "wrap-up request must not offer tools"
    );
    let wrap_system = chat[2].body["messages"][0]["content"].as_str().unwrap();
    assert!(
        wrap_system.contains("Step limit reached"),
        "wrap-up instruction missing: {wrap_system}"
    );
    // The second tool request saw the explicit permission denial from step 1.
    let second = chat[1].body["messages"].as_array().unwrap();
    let tool_msg = second.iter().find(|m| m["role"] == "tool").unwrap();
    assert!(
        tool_msg["content"]
            .as_str()
            .unwrap()
            .contains("permission denied for shell"),
        "{tool_msg}"
    );
    // The wrap-up answer was persisted as the final assistant message; no Error event was emitted.
    let loaded = rt.load_session(&session.meta.id).unwrap();
    let last = loaded.messages.last().unwrap();
    assert!(last
        .text()
        .contains("Step limit reached; here is what I finished"));
    let mut saw_error = false;
    while let Ok(event) = rx.try_recv() {
        if matches!(event, AgentEvent::Error(_)) {
            saw_error = true;
        }
    }
    assert!(
        !saw_error,
        "wrap-up must finish cleanly without a Turn failed error"
    );
}

#[tokio::test]
async fn missing_go_login_surfaces_actionable_error_before_any_model_call() {
    // Clear any ambient key so the test proves the *unauthenticated* path even
    // when the developer's shell exports OPENCODE_API_KEY.
    let saved: Vec<(&str, Option<String>)> = ["OCR_API_KEY", "OPENCODE_API_KEY"]
        .into_iter()
        .map(|name| (name, std::env::var(name).ok()))
        .collect();
    for (name, _) in &saved {
        std::env::remove_var(name);
    }
    let (server, _captured) = mock_go(Arc::new(|req| match req.path.as_str() {
        "/v1/models" => models_response(),
        _ => (500, "application/json".into(), "{}".into()),
    }))
    .await;
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let paths = Paths {
        root: temp.path().join("home"),
        config_dir: temp.path().join("home/config"),
        data_dir: temp.path().join("home/data"),
        cache_dir: temp.path().join("home/cache"),
        legacy_config_dir: None,
        isolated: true,
    };
    let store = AuthStore::load(paths.auth_file()).unwrap(); // no credentials
    let rt = AgentRuntime::new(
        &workspace,
        Config::default(),
        paths,
        Arc::new(Mutex::new(store)),
        build_http_client(),
    )
    .unwrap()
    .with_go_base(&server);
    let mut session = rt.create_session("", None).unwrap();
    let (tx, _rx) = mpsc::unbounded_channel();
    let err = rt
        .run_turn(
            &mut session,
            "hello",
            RunOptions::default(),
            Arc::new(AutoApprover),
            tx,
        )
        .await
        .unwrap_err();
    let message = err.to_string();
    assert!(message.contains("ocr auth login opencode"), "{message}");
    for (name, value) in saved {
        match value {
            Some(value) => std::env::set_var(name, value),
            None => std::env::remove_var(name),
        }
    }
    // Give any background server task a moment; no panic expected.
    tokio::time::sleep(Duration::from_millis(1)).await;
}

/// Approver that queues a steering nudge the moment the turn asks for a tool,
/// which is a deterministic "user typed while the turn was streaming" moment.
struct SteeringApprover {
    runtime: Arc<AgentRuntime>,
    nudge: String,
    accepted: StdMutex<Option<bool>>,
}

#[async_trait::async_trait]
impl Approver for SteeringApprover {
    async fn approve(&self, _request: &PermissionRequest) -> PermissionDecision {
        *self.accepted.lock().unwrap() = Some(self.runtime.steer(&self.nudge));
        PermissionDecision::Allow
    }
}

/// Mid-turn steering: a prompt submitted while a turn is streaming must reach the
/// model at the next step boundary inside the same turn, not cancel or wait for it.
#[tokio::test]
async fn mid_turn_steering_appends_user_message_at_step_boundary() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let chat_calls = Arc::new(AtomicUsize::new(0));
    let calls = chat_calls.clone();
    let (server, captured) = mock_go(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/models") => models_response(),
            ("POST", "/openai/v1/chat/completions") => {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // Step 0 asks for a permission-gated shell call, so the approver
                    // hands the nudge to the runtime at a deterministic moment while
                    // the turn is genuinely running (no sleep-based race).
                    sse(&[&tool_call_chunk(
                        "call_steer_1",
                        "shell",
                        r#"{"command":"echo hi"}"#,
                    )])
                } else {
                    // Later steps see the steered user message and finish.
                    sse(&[&text_chunk("Steered content received.")])
                }
            }
            _ => (404, "text/plain".into(), "not found".into()),
        }
    }))
    .await;

    let (temp, rt) = runtime(&server, "build").await;
    let rt = Arc::new(rt);
    let mut session = rt.create_session("build", None).unwrap();
    let (tx, rx) = mpsc::unbounded_channel();

    // The build agent asks permission before running the tool; the approver queues
    // the nudge right then, which is exactly "the user typed while the turn streamed".
    let approver = Arc::new(SteeringApprover {
        runtime: rt.clone(),
        nudge: "please also check the parser".into(),
        accepted: StdMutex::new(None),
    });

    let outcome = rt
        .run_turn(
            &mut session,
            "initial request",
            RunOptions {
                agent: "build".into(),
                max_steps: Some(4),
                ..Default::default()
            },
            approver.clone(),
            tx,
        )
        .await
        .unwrap();
    let _events = drain(rx).await;
    assert_eq!(
        *approver.accepted.lock().unwrap(),
        Some(true),
        "a steer queued while the turn was streaming must be accepted"
    );

    // The steering prompt became a real user message persisted in the same session.
    let loaded = rt.load_session(&session.meta.id).unwrap();
    let user_texts: Vec<String> = loaded
        .messages
        .iter()
        .filter(|m| m.role == "user")
        .map(|m| m.text())
        .collect();
    assert!(
        user_texts
            .iter()
            .any(|t| t.contains("please also check the parser")),
        "steering must be persisted as a user message: {user_texts:?}"
    );
    assert!(
        outcome.text.contains("Steered content received"),
        "the same turn must continue after steering: {}",
        outcome.text
    );
    assert!(
        outcome.pending_steers.is_empty(),
        "a consumed steer must not be reported as pending: {:?}",
        outcome.pending_steers
    );

    // The follow-up model call must include the steered message in its transcript.
    let requests: Vec<Request> = captured
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.path == "/openai/v1/chat/completions")
        .cloned()
        .collect();
    assert!(requests.len() >= 2, "expected at least two model steps");
    let last = &requests[requests.len() - 1].body;
    let messages = last["messages"].as_array().unwrap();
    let seen = messages.iter().any(|m| {
        m["role"] == "user"
            && m["content"]
                .as_str()
                .map(|c| c.contains("please also check the parser"))
                .unwrap_or(false)
    });
    assert!(seen, "steered message must be in the next model call: {last}");
    drop(temp);
}

/// A nudge typed during the turn's LAST step has no step boundary left to consume
/// it. It must be handed back to the caller (not parked in the runtime inbox) so it
/// neither leaks into the next turn nor silently disappears.
#[tokio::test]
async fn unconsumed_steer_is_returned_instead_of_leaking_into_the_next_turn() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let chat_calls = Arc::new(AtomicUsize::new(0));
    let calls = chat_calls.clone();
    let (server, captured) = mock_go(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/models") => models_response(),
            ("POST", "/openai/v1/chat/completions") => {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // Only step: a permission-gated shell call, so the approver can
                    // queue a nudge while the turn is definitely running.
                    sse(&[&tool_call_chunk(
                        "call_bash_1",
                        "shell",
                        r#"{"command":"echo hi"}"#,
                    )])
                } else {
                    sse(&[&text_chunk("All done.")])
                }
            }
            _ => (404, "application/json".into(), "{}".into()),
        }
    }))
    .await;

    let (temp, rt) = runtime(&server, "build").await;
    let rt = Arc::new(rt);
    let mut session = rt.create_session("build", None).unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    let approver = Arc::new(SteeringApprover {
        runtime: rt.clone(),
        nudge: "also write the README".into(),
        accepted: StdMutex::new(None),
    });
    // `max_steps: 1` ends the turn right after step 0, so the nudge queued during
    // that step is never drained at a step boundary.
    let outcome = rt
        .run_turn(
            &mut session,
            "run a command",
            RunOptions {
                agent: "build".into(),
                max_steps: Some(1),
                ..Default::default()
            },
            approver.clone(),
            tx,
        )
        .await
        .unwrap();
    let _events = drain(rx).await;
    assert_eq!(
        *approver.accepted.lock().unwrap(),
        Some(true),
        "the runtime must accept a nudge while a turn is active"
    );
    assert_eq!(
        outcome.pending_steers,
        vec!["also write the README".to_string()],
        "an unconsumed nudge must be handed back to the caller"
    );

    // The next turn must NOT pick the nudge up: it belongs to whoever queued it.
    let (tx2, rx2) = mpsc::unbounded_channel();
    rt.run_turn(
        &mut session,
        "next request",
        RunOptions {
            agent: "build".into(),
            max_steps: Some(2),
            ..Default::default()
        },
        Arc::new(AutoApprover),
        tx2,
    )
    .await
    .unwrap();
    let _events = drain(rx2).await;
    let requests: Vec<Request> = captured
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.path == "/openai/v1/chat/completions")
        .cloned()
        .collect();
    let next_turn = &requests[requests.len() - 1].body;
    assert!(
        !next_turn.to_string().contains("also write the README"),
        "an unconsumed nudge must not leak into the next turn: {next_turn}"
    );
    // And a steer with no turn running is refused rather than parked.
    assert!(
        !rt.steer("stray nudge"),
        "steering outside a running turn must be refused"
    );
    drop(temp);
}
