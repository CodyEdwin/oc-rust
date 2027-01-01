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

/// Live evidence (Cody Reichenbach's cm-research session, 2027-01-01): a turn ran
/// 68 steps of identical read-only exploration without writing a single visible
/// word. An identical read-only call must not run again in the same turn; the model
/// gets a suppression note pushing it to answer instead.
#[tokio::test]
async fn repeated_read_only_tool_call_is_suppressed_instead_of_re_executed() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let chat_calls = Arc::new(AtomicUsize::new(0));
    let calls = chat_calls.clone();
    let (server, captured) = mock_go(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/models") => models_response(),
            ("POST", "/openai/v1/chat/completions") => {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                // Steps 0 and 1 ask for the *same* grep; step 2 only runs when the
                // repeat was suppressed and the model was told to answer.
                if n < 2 {
                    sse(&[&tool_call_chunk(
                        &format!("call_grep_{n}"),
                        "grep",
                        r#"{"pattern":"DisableBot","path":"."}"#,
                    )])
                } else {
                    sse(&[&text_chunk("Bots stay enabled; here is the answer.")])
                }
            }
            _ => (404, "application/json".into(), "{}".into()),
        }
    }))
    .await;
    let (temp, rt) = runtime(&server, "autopilot").await;
    let workspace = rt.workspace().to_path_buf();
    std::fs::write(workspace.join("notes.md"), "DisableBot = false\n").unwrap();

    let mut session = rt.create_session("autopilot", None).unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    let outcome = rt
        .run_turn(
            &mut session,
            "do bots get to shoot?",
            RunOptions::default(),
            Arc::new(AutoApprover),
            tx,
        )
        .await
        .unwrap();
    let _events = drain(rx).await;
    assert_eq!(outcome.steps, 3);
    assert_eq!(
        outcome.tool_calls, 2,
        "both calls are recorded, but the second one never ran"
    );

    let requests: Vec<Request> = captured
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.path == "/openai/v1/chat/completions")
        .cloned()
        .collect();
    assert_eq!(requests.len(), 3);
    // The first grep returned real matches; the replay of the same call got the note.
    let second = requests[2].body["messages"].as_array().unwrap();
    let tool_results: Vec<&str> = second
        .iter()
        .filter(|m| m["role"] == "tool")
        .filter_map(|m| m["content"].as_str())
        .collect();
    assert!(
        tool_results
            .iter()
            .any(|r| r.contains("already ran in this turn")),
        "the repeated call must be answered with a suppression note: {tool_results:?}"
    );
    assert!(
        tool_results
            .iter()
            .any(|r| r.contains("write your visible answer")),
        "the note must push the model to answer: {tool_results:?}"
    );
    assert_eq!(
        tool_results.iter().filter(|r| r.contains("notes.md")).count(),
        1,
        "the grep must only have been executed once: {tool_results:?}"
    );
    drop(temp);
}

/// A state-changing call clears the read memo, so a legitimate re-read after an
/// edit is never suppressed.
#[tokio::test]
async fn read_after_a_write_runs_again() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let chat_calls = Arc::new(AtomicUsize::new(0));
    let calls = chat_calls.clone();
    let (server, captured) = mock_go(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/models") => models_response(),
            ("POST", "/openai/v1/chat/completions") => {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                match n {
                    0 => sse(&[&tool_call_chunk("call_read_1", "read", r#"{"path":"notes.md"}"#)]),
                    1 => sse(&[&tool_call_chunk(
                        "call_write_1",
                        "write",
                        r#"{"path":"notes.md","content":"changed\n"}"#,
                    )]),
                    2 => sse(&[&tool_call_chunk("call_read_2", "read", r#"{"path":"notes.md"}"#)]),
                    _ => sse(&[&text_chunk("Read it back after the write.")]),
                }
            }
            _ => (404, "application/json".into(), "{}".into()),
        }
    }))
    .await;
    let (temp, rt) = runtime(&server, "autopilot").await;
    std::fs::write(rt.workspace().join("notes.md"), "original\n").unwrap();

    let mut session = rt.create_session("autopilot", None).unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    rt.run_turn(
        &mut session,
        "update notes.md and re-read it",
        RunOptions::default(),
        Arc::new(AutoApprover),
        tx,
    )
    .await
    .unwrap();
    let _events = drain(rx).await;

    let requests: Vec<Request> = captured
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.path == "/openai/v1/chat/completions")
        .cloned()
        .collect();
    let last = requests.last().unwrap();
    let tool_results: Vec<&str> = last.body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .filter_map(|m| m["content"].as_str())
        .collect();
    assert!(
        tool_results.iter().any(|r| r.contains("changed")),
        "the re-read after the write must see the new content: {tool_results:?}"
    );
    assert!(
        !tool_results
            .iter()
            .any(|r| r.contains("already ran in this turn")),
        "a read after a state change must never be suppressed: {tool_results:?}"
    );
    drop(temp);
}

/// The stall guard: a turn that keeps making silent, non-changing calls must be
/// forced into a tool-free answer instead of spinning for 68 steps.
#[tokio::test]
async fn silent_stall_is_forced_into_a_tool_free_answer() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let chat_calls = Arc::new(AtomicUsize::new(0));
    let calls = chat_calls.clone();
    let (server, captured) = mock_go(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/models") => models_response(),
            ("POST", "/openai/v1/chat/completions") => {
                if req.body["tools"].as_array().map(|a| a.is_empty()).unwrap_or(true) {
                    return sse(&[&text_chunk("Loop guard: here is my answer.")]);
                }
                let n = calls.fetch_add(1, Ordering::SeqCst);
                // Every step is a *new* read-only call (so repeat suppression can
                // never be what stops it) and never produces visible text.
                sse(&[&tool_call_chunk(
                    &format!("call_grep_{n}"),
                    "grep",
                    &format!(r#"{{"pattern":"needle{n}","path":"."}}"#),
                )])
            }
            _ => (404, "application/json".into(), "{}".into()),
        }
    }))
    .await;
    let (temp, rt) = runtime(&server, "autopilot").await;
    std::fs::write(rt.workspace().join("notes.md"), "nothing here\n").unwrap();

    let mut session = rt.create_session("autopilot", None).unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    let outcome = rt
        .run_turn(
            &mut session,
            "find the needle",
            RunOptions {
                // Far above the stall limit: the loop guard, not the step limit,
                // must stop this turn.
                max_steps: Some(200),
                ..Default::default()
            },
            Arc::new(AutoApprover),
            tx,
        )
        .await
        .unwrap();
    let _events = drain(rx).await;
    assert!(
        outcome.text.contains("Loop guard: here is my answer."),
        "the forced wrap-up must produce visible text: {}",
        outcome.text
    );
    let requests: Vec<Request> = captured
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.path == "/openai/v1/chat/completions")
        .cloned()
        .collect();
    assert_eq!(
        requests.len(),
        ocr_agent::guard::STALL_LIMIT + 1,
        "the loop must stop at the stall limit, not the 200-step budget"
    );
    let last = requests.last().unwrap();
    assert!(
        last.body["tools"].is_null(),
        "the wrap-up request must offer no tools"
    );
    let system = last.body["messages"][0]["content"].as_str().unwrap();
    assert!(
        system.contains("Loop guard tripped"),
        "the wrap-up must explain why it stopped: {system}"
    );
    // The stall reminder was appended to the transcript before the wrap-up.
    let third = requests[3].body["messages"].as_array().unwrap();
    let last_message = third.last().unwrap();
    assert!(
        last_message["content"]
            .as_str()
            .unwrap()
            .contains("no visible reply yet"),
        "after a few silent steps the request must carry the stall reminder: {last_message}"
    );
    drop(temp);
}

/// The reminder is ephemeral: it is appended to the outgoing request only and is
/// never persisted into the session transcript.
#[tokio::test]
async fn stall_reminder_is_not_persisted_into_the_session() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let chat_calls = Arc::new(AtomicUsize::new(0));
    let calls = chat_calls.clone();
    let (server, _captured) = mock_go(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/models") => models_response(),
            ("POST", "/openai/v1/chat/completions") => {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                if n < 4 {
                    sse(&[&tool_call_chunk(
                        &format!("call_grep_{n}"),
                        "grep",
                        &format!(r#"{{"pattern":"needle{n}","path":"."}}"#),
                    )])
                } else {
                    sse(&[&text_chunk("Answered after the reminder.")])
                }
            }
            _ => (404, "application/json".into(), "{}".into()),
        }
    }))
    .await;
    let (temp, rt) = runtime(&server, "autopilot").await;
    std::fs::write(rt.workspace().join("notes.md"), "nothing here\n").unwrap();

    let mut session = rt.create_session("autopilot", None).unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    rt.run_turn(
        &mut session,
        "find the needle",
        RunOptions::default(),
        Arc::new(AutoApprover),
        tx,
    )
    .await
    .unwrap();
    let _events = drain(rx).await;
    let loaded = rt.load_session(&session.meta.id).unwrap();
    let persisted: String = loaded
        .messages
        .iter()
        .map(|m| m.text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !persisted.contains("no visible reply yet"),
        "the stall reminder must stay ephemeral: {persisted}"
    );
    drop(temp);
}

#[tokio::test]
async fn a_drifted_reply_is_nudged_back_within_the_same_turn() {
    let chat_calls = Arc::new(AtomicUsize::new(0));
    let calls = chat_calls.clone();
    let (server, captured) = mock_go(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/models") => models_response(),
            ("POST", "/openai/v1/chat/completions") => {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // Drifted reply *and* a tool call, so the turn continues and
                    // the guard gets a chance to nudge the next request.
                    sse(&[
                        &text_chunk("为稳妥起见，我再检查一下这个仓库的内容。"),
                        &tool_call_chunk("call_read_1", "read", r#"{"path":"notes.md"}"#),
                    ])
                } else {
                    sse(&[&text_chunk("Back in English: notes.md is clear.")])
                }
            }
            _ => (404, "application/json".into(), "{}".into()),
        }
    }))
    .await;
    let (temp, rt) = runtime(&server, "autopilot").await;
    std::fs::write(rt.workspace().join("notes.md"), "hello\n").unwrap();

    let mut session = rt.create_session("autopilot", None).unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    rt.run_turn(
        &mut session,
        "check the notes file",
        RunOptions::default(),
        Arc::new(AutoApprover),
        tx,
    )
    .await
    .unwrap();
    let _events = drain(rx).await;

    let requests: Vec<_> = captured
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.path == "/openai/v1/chat/completions")
        .cloned()
        .collect();
    assert_eq!(requests.len(), 2, "the tool call continues the turn");
    let second_tail = serde_json::to_string(&requests[1].body["messages"]).unwrap();
    assert!(
        second_tail.contains("reply language drifted"),
        "the language reminder must sit at the tail of the next request: {second_tail}"
    );
    // Ephemeral, like the stall reminder: never persisted into the session.
    let loaded = rt.load_session(&session.meta.id).unwrap();
    let persisted: String = loaded
        .messages
        .iter()
        .map(|m| m.text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !persisted.contains("reply language drifted"),
        "the language reminder must stay ephemeral: {persisted}"
    );
    drop(temp);
}

/// Cody Reichenbach's rule: while a lifecycle run is active he must never have to
/// type "continue". When the model ends a turn with prose only and the run still
/// has open tasks, the runtime itself appends a real user message and keeps going.
#[tokio::test]
async fn active_lifecycle_run_auto_continues_without_a_continue_from_cody() {
    let chat_calls = Arc::new(AtomicUsize::new(0));
    let calls = chat_calls.clone();
    let (server, captured) = mock_go(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/models") => models_response(),
            ("POST", "/openai/v1/chat/completions") => {
                match calls.fetch_add(1, Ordering::SeqCst) {
                    // 1: the model stops and hands control back, which is exactly
                    // what Cody Reichenbach must never have to notice.
                    0 => sse(&[&text_chunk("I have finished step one; shall I continue?")]),
                    // 2: nudged by the runtime, it does real work and closes the
                    // only open task.
                    1 => sse(&[
                        &tool_call_chunk(
                            "call_lc_1",
                            "lifecycle",
                            r#"{"action":"task","id":"t1","status":"done","detail":"done by the loop"}"#,
                        ),
                        "[DONE]",
                    ]),
                    // 3: nothing is open any more, so this prose ends the turn.
                    _ => sse(&[&text_chunk("Continued on my own and finished the run.")]),
                }
            }
            _ => (404, "application/json".into(), "{}".into()),
        }
    }))
    .await;
    let (temp, rt) = runtime(&server, "autopilot").await;
    let workspace = rt.workspace().to_path_buf();
    // A live run: active, in Build, with one open task and no run pointer beyond
    // the `current` file the CLI always writes.
    let run_dir = workspace.join(".ocr/lifecycle/runs/lc-20270101120000-7");
    std::fs::create_dir_all(&run_dir).unwrap();
    std::fs::write(
        run_dir.join("state.json"),
        json!({
            "id": "lc-20270101120000-7",
            "title": "Auto-continue run",
            "goal": "Never make Cody type continue",
            "target": "released",
            "autonomy": "autopilot",
            "status": "active",
            "phase": "build",
            "created_at": 1_700_000_000u64,
            "updated_at": 1_700_000_100u64,
            "criteria": [],
            "tasks": [{"id": "t1", "title": "open task", "status": "todo"}],
            "evidence": [],
            "decisions": [],
            "findings": [],
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(workspace.join(".ocr/lifecycle/current"), "lc-20270101120000-7\n").unwrap();

    let mut session = rt.create_session("autopilot", None).unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    let outcome = rt
        .run_turn(
            &mut session,
            "work the run",
            RunOptions::default(),
            Arc::new(AutoApprover),
            tx,
        )
        .await
        .unwrap();
    let events = drain(rx).await;
    assert!(
        outcome.text.contains("Continued on my own"),
        "the second reply must be the one returned: {}",
        outcome.text
    );
    let requests: Vec<Request> = captured
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.path == "/openai/v1/chat/completions")
        .cloned()
        .collect();
    assert_eq!(
        requests.len(),
        3,
        "the runtime must carry on by itself after the prose-only step, then stop once the task closed"
    );
    let tail = serde_json::to_string(&requests[1].body["messages"]).unwrap();
    assert!(
        tail.contains("lifecycle run for this workspace is still ACTIVE"),
        "the auto-continue prompt must reach the model as a user message: {tail}"
    );
    let after_close = serde_json::to_string(&requests[2].body["messages"]).unwrap();
    assert_eq!(
        after_close
            .matches("lifecycle run for this workspace is still ACTIVE")
            .count(),
        1,
        "the continuation is injected once; once the task is closed nothing is open to nudge: {after_close}"
    );
    // The nudged work really landed: the loop's own tool call closed the task.
    let state: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(workspace.join(".ocr/lifecycle/runs/lc-20270101120000-7/state.json"))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        state["tasks"][0]["status"], "done",
        "the nudged step must have updated the real run state: {state}"
    );
    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::UserSteered { text, .. } if text.contains("lifecycle run for this workspace is still ACTIVE")
        )),
        "the TUI must be told a continuation was injected: {events:?}"
    );
    // A real message, so a restart mid-run keeps the same transcript.
    let loaded = rt.load_session(&session.meta.id).unwrap();
    let persisted: String = loaded
        .messages
        .iter()
        .map(|m| m.text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        persisted.contains("lifecycle run for this workspace is still ACTIVE"),
        "the continuation must be persisted, not ephemeral: {persisted}"
    );
    drop(temp);
}

/// The mirror rule: a `blocked` run (only Cody Reichenbach can answer) and a
/// finished run with nothing open must hand control straight back.
#[test]
fn auto_continue_only_fires_for_an_active_run_with_open_work() {
    use ocr_agent::guard::{
        lifecycle_continue_prompt, LIFECYCLE_CONTINUE_CRITERIA, LIFECYCLE_CONTINUE_TASKS,
    };
    assert_eq!(
        lifecycle_continue_prompt(true, false, 3, 0),
        Some(LIFECYCLE_CONTINUE_TASKS)
    );
    assert_eq!(
        lifecycle_continue_prompt(true, false, 0, 2),
        Some(LIFECYCLE_CONTINUE_CRITERIA)
    );
    assert_eq!(lifecycle_continue_prompt(false, false, 3, 2), None);
    assert_eq!(lifecycle_continue_prompt(true, true, 3, 2), None);
    assert_eq!(lifecycle_continue_prompt(true, false, 0, 0), None);
}

/// The live cm-research pattern, reproduced: the model re-runs the *same*
/// read-only `cd … && grep …` shell chain on step after step without writing a
/// word (evidence: 68 such steps in one turn, 46 of them restating the request).
/// The guard must suppress the repeat, and the turn must still end with an
/// answer instead of spinning to the step limit.
#[tokio::test]
async fn looping_read_only_shell_chain_is_suppressed_and_answer_arrives() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let chat_calls = Arc::new(AtomicUsize::new(0));
    let calls = chat_calls.clone();
    let (server, captured) = mock_go(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/models") => models_response(),
            ("POST", "/openai/v1/chat/completions") => {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                if n < 3 {
                    // Identical command every step, exactly like the live loop.
                    sse(&[&tool_call_chunk(
                        &format!("call_loop_{n}"),
                        "shell",
                        r#"{"command":"grep -rn DisableBot . | head -20"}"#,
                    )])
                } else {
                    sse(&[&text_chunk("Yes — bots stay enabled and can shoot.")])
                }
            }
            _ => (404, "application/json".into(), "{}".into()),
        }
    }))
    .await;
    let (temp, rt) = runtime(&server, "autopilot").await;
    let workspace = rt.workspace().to_path_buf();
    std::fs::write(workspace.join("notes.md"), "DisableBot = false\n").unwrap();

    let mut session = rt.create_session("autopilot", None).unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    let outcome = rt
        .run_turn(
            &mut session,
            "do bots get to shoot and kill?",
            RunOptions::default(),
            Arc::new(AutoApprover),
            tx,
        )
        .await
        .unwrap();
    let _events = drain(rx).await;
    assert!(
        outcome.text.contains("bots stay enabled"),
        "the loop must end in a visible answer: {}",
        outcome.text
    );
    let requests: Vec<Request> = captured
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.path == "/openai/v1/chat/completions")
        .cloned()
        .collect();
    assert_eq!(requests.len(), 4, "one real grep, then repeats suppressed");
    let last = requests.last().unwrap();
    let tool_results: Vec<&str> = last.body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .filter_map(|m| m["content"].as_str())
        .collect();
    assert_eq!(
        tool_results.iter().filter(|r| r.contains("notes.md")).count(),
        1,
        "the grep chain must only execute once: {tool_results:?}"
    );
    assert!(
        tool_results
            .iter()
            .filter(|r| r.contains("already ran in this turn"))
            .count()
            >= 1,
        "the repeated chain must get a suppression note: {tool_results:?}"
    );
    drop(temp);
}

/// The injected `<ocr-memory>` digest and the `memory` tool must read the same
/// store at session start: lifecycle artifacts on disk are synced into the memory
/// database when the runtime opens, so `memory status`/`list` never report an empty
/// project while the digest already lists memories (Cody Reichenbach's report,
/// 2027-01-01, ~/ocr_issues.md item 3).
#[tokio::test]
async fn runtime_syncs_lifecycle_memories_so_tool_and_digest_agree_at_startup() {
    let (server, _captured) = mock_go(Arc::new(|req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/v1/models") => models_response(),
        _ => (404, "application/json".into(), "{}".into()),
    }))
    .await;
    let (temp, rt) = runtime(&server, "autopilot").await;
    let workspace = rt.workspace().to_path_buf();
    // A lifecycle run on disk, exactly the layout `ocr` writes today.
    let run_dir = workspace.join(".ocr/lifecycle/runs/lc-20270101000000-1");
    std::fs::create_dir_all(&run_dir).unwrap();
    std::fs::write(
        run_dir.join("state.json"),
        json!({
            "id": "lc-20270101000000-1",
            "title": "Startup sync run",
            "goal": "Make the memory tool agree with the injected digest",
            "target": "released",
            "autonomy": "autopilot",
            "status": "active",
            "phase": "build",
            "created_at": 1_700_000_000u64,
            "updated_at": 1_700_000_100u64,
            "criteria": [],
            "tasks": [{"id": "t1", "title": "do it", "status": "todo"}],
            "evidence": [],
            "decisions": [],
            "findings": [],
        })
        .to_string(),
    )
    .unwrap();
    // The `current` pointer a live workspace always has, so the digest's lifecycle
    // block resolves the run too (a stale legacy dir alone has no pointer).
    std::fs::write(workspace.join(".ocr/lifecycle/current"), "lc-20270101000000-1\n").unwrap();
    drop(rt);

    // Opening a runtime in that workspace must sync the run into the memory DB
    // without anyone calling `memory action=sync_lifecycle` by hand.
    let reopened = AgentRuntime::new(
        &workspace,
        Config::default(),
        ocr_config::Paths {
            root: temp.path().join("home"),
            config_dir: temp.path().join("home/config"),
            data_dir: temp.path().join("home/data"),
            cache_dir: temp.path().join("home/cache"),
            legacy_config_dir: None,
            isolated: true,
        },
        Arc::new(Mutex::new(
            AuthStore::load(temp.path().join("home/data/auth.json")).unwrap(),
        )),
        build_http_client(),
    )
    .unwrap();
    let memory_arc = reopened.memory();
    let mut memory = memory_arc.lock().await;
    let status = memory.status().unwrap();
    assert!(
        status.total > 0,
        "the lifecycle run must be synced into the store at startup: {status:?}"
    );
    let digest = memory
        .digest(ocr_memory::DEFAULT_DIGEST_CHARS, Some("ses_startup"))
        .unwrap();
    let listed = memory
        .search(&ocr_memory::SearchInput {
            query: Some("Startup sync run".into()),
            ..Default::default()
        })
        .unwrap();
    assert!(
        !listed.is_empty(),
        "the memory tool must see what the digest shows: {digest}"
    );
    assert!(
        digest.contains("Startup sync run") || digest.contains("lc-20270101000000-1"),
        "the digest must carry the synced run: {digest}"
    );
    drop(temp);
}

/// Regression test for `oc_0009`: a model that calls the shell tool by its
/// upstream OpenCode name `bash` must reach the shell tool through the
/// availability gate and the permission gate, instead of being denied with
/// "tool `bash` is not available for agent `autopilot`" and burning a turn.
#[tokio::test]
async fn model_supplied_bash_alias_reaches_the_shell_tool() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let chat_calls = Arc::new(AtomicUsize::new(0));
    let calls = chat_calls.clone();
    let (server, captured) = mock_go(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/models") => models_response(),
            ("POST", "/openai/v1/chat/completions") => {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // The model calls it `bash`; ocr ships the tool as `shell`.
                    sse(&[&tool_call_chunk(
                        "call_bash_1",
                        "bash",
                        r#"{"command":"printf alias-ok"}"#,
                    )])
                } else {
                    sse(&[&text_chunk("The alias ran.")])
                }
            }
            _ => (404, "application/json".into(), "{}".into()),
        }
    }))
    .await;
    let (temp, rt) = runtime(&server, "autopilot").await;
    let mut session = rt.create_session("autopilot", None).unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    let outcome = rt
        .run_turn(
            &mut session,
            "run a command",
            RunOptions::default(),
            Arc::new(AutoApprover),
            tx,
        )
        .await
        .unwrap();
    let _events = drain(rx).await;

    // The alias must not be rejected: the tool ran and produced real output.
    let requests: Vec<Request> = captured
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.path == "/openai/v1/chat/completions")
        .cloned()
        .collect();
    assert!(requests.len() >= 2, "expected a follow-up step after the tool");
    let second = requests[1].body["messages"].as_array().unwrap();
    let tool_msg = second.iter().find(|m| m["role"] == "tool").unwrap();
    let content = tool_msg["content"].as_str().unwrap();
    assert!(
        !content.contains("is not available for agent"),
        "the `bash` alias must pass the availability gate: {content}"
    );
    assert!(
        content.contains("alias-ok"),
        "the `bash` alias must execute the shell tool: {content}"
    );

    // The transcript records the canonical name, so resumed sessions and the UI
    // show one consistent tool name.
    let loaded = rt.load_session(&session.meta.id).unwrap();
    let (_, name, _, _, _) = loaded.messages[1].tools().next().unwrap();
    assert_eq!(name, "shell");
    assert!(outcome.text.contains("alias"), "{}", outcome.text);
    drop(temp);
}

/// `/compact` must actually cut the tokens a long run sends, not just tidy the view.
///
/// Builds a session with a long history, compacts it with one model call, and
/// asserts that the *next* request is built from the short handoff note instead of
/// the whole transcript — the entire point of the feature for a conversation as
/// long as Cody Reichenbach's.
#[tokio::test]
async fn compaction_replaces_history_so_the_next_request_is_small() {
    let (server, requests) = mock_go(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/models") => models_response(),
            ("POST", "/openai/v1/chat/completions") => {
                // The compaction request asks for a summary; the follow-up turn is a
                // normal answer. Both are plain text here.
                sse(&[&text_chunk(
                    "## Summary\nReduce token spend on long runs.\n## Requirements\nCompact without losing the tail.\n## Decisions\nKeep the recent exchange verbatim.\n## Work State\nCompacted.\n## Next Move\nVerify the next request is small.",
                )])
            }
            _ => (404, "application/json".into(), "{}".into()),
        }
    }))
    .await;
    let (temp, rt) = runtime(&server, "autopilot").await;

    // A conversation with real weight in it: many turns with long bodies.
    let mut session = rt.create_session("autopilot", None).unwrap();
    let filler = "x".repeat(1_500);
    for turn in 0..12 {
        rt.session_store()
            .append_message(
                &mut session,
                ocr_session::Message::user(format!("question {turn} {filler}")),
            )
            .unwrap();
        let mut assistant = ocr_session::Message::assistant(None, None);
        assistant
            .parts
            .push(ocr_session::Part::text(format!("answer {turn} {filler}")));
        rt.session_store()
            .append_message(&mut session, assistant)
            .unwrap();
    }
    let before_messages = session.messages.len();
    assert_eq!(before_messages, 24, "the fixture must have a long transcript");

    // One compaction call replaces the history with a checkpoint note... plus the
    // recent tail, exactly like upstream OpenCode's compaction.
    let summary = rt
        .compact_session(&mut session, RunOptions::default())
        .await
        .unwrap();
    assert!(
        summary.text().contains("<conversation-checkpoint>"),
        "the note is a checkpoint, not a fresh instruction: {:?}",
        summary.text()
    );
    assert!(
        summary.text().contains("## Work State"),
        "the summary keeps the upstream section list: {:?}",
        summary.text()
    );
    // The note replaces the OLD history; the newest exchange stays verbatim.
    assert!(
        session.messages.len() > 1 && session.messages.len() < before_messages,
        "compaction must summarise the old turns and keep the recent tail, got {} messages",
        session.messages.len()
    );
    let last = session.messages.last().unwrap();
    assert!(
        last.text().contains("answer 11"),
        "the newest answer must survive compaction: {:?}",
        last.text()
    );
    let kept = session.messages.len() - 1;
    let total_kept: usize = session.messages[1..]
        .iter()
        .map(|m| m.text().chars().count())
        .sum();
    // The mock model advertises a 100k context, so the tail budget is
    // transcript_budget/4 = 55 000 chars. The kept tail must stay inside a bound
    // of that order, not silently keep the whole history.
    assert!(
        kept >= 1 && total_kept <= 60_000,
        "the kept tail must stay inside its budget, got {total_kept} chars over {kept} messages"
    );
    assert!(
        !session.messages[1..]
            .iter()
            .any(|m| m.text().contains("question 0 ")),
        "the oldest turns must be pruned, not kept: the checkpoint replaces them"
    );
    let reloaded = rt.load_session(&session.meta.id).unwrap();
    assert_eq!(
        reloaded.messages.len(),
        session.messages.len(),
        "compaction is persisted, so a restart does not bring the old history back"
    );
    assert_eq!(
        reloaded.messages[0].text(),
        session.messages[0].text(),
        "the persisted transcript must start with the checkpoint note"
    );

    // Now run a normal turn and inspect what the model was actually sent.
    requests.lock().unwrap().clear();
    let mut session = reloaded;
    let (tx, rx) = mpsc::unbounded_channel();
    rt.run_turn(
        &mut session,
        "continue where we left off",
        RunOptions::default(),
        Arc::new(AutoApprover),
        tx,
    )
    .await
    .unwrap();
    let _events = drain(rx).await;

    let sent = requests
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.path == "/openai/v1/chat/completions")
        .expect("the turn must have called the model")
        .body["messages"]
        .to_string();
    assert!(
        sent.contains("## Work State") && sent.contains("## Summary"),
        "the summary must reach the next request: {sent}"
    );
    assert!(
        sent.contains("answer 11"),
        "the kept tail must reach the next request too, not just the note: {sent}"
    );
    assert!(
        !sent.contains("question 0 "),
        "the old history must NOT be sent again after compaction: {sent}"
    );
    assert!(
        sent.len() < 40_000,
        "the next request must be small: {} chars",
        sent.len()
    );
    drop(temp);
}

/// Compaction of an empty session is an error, not a silent no-op model call.
#[tokio::test]
async fn compaction_of_an_empty_session_is_rejected() {
    let (server, _cap) = mock_go(Arc::new(|req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/v1/models") => models_response(),
        _ => (404, "application/json".into(), "{}".into()),
    }))
    .await;
    let (temp, rt) = runtime(&server, "autopilot").await;
    let mut session = rt.create_session("autopilot", None).unwrap();
    let error = rt
        .compact_session(&mut session, RunOptions::default())
        .await
        .unwrap_err();
    assert!(
        matches!(error, ocr_agent::AgentError::EmptyPrompt),
        "expected an empty-prompt error, got {error:?}"
    );
    drop(temp);
}
