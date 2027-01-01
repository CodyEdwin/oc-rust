//! End-to-end tests of the `ocr` binary against local mock Console/Go servers.

use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::process::Command;

#[derive(Clone, Debug)]
struct MockRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl MockRequest {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

type Responder = Arc<dyn Fn(&MockRequest) -> (u16, String, String) + Send + Sync>;

struct Mock {
    base: String,
    captured: Arc<Mutex<Vec<MockRequest>>>,
}

async fn start_mock(responder: Responder) -> Mock {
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
                let mut first = lines.next().unwrap_or_default().split_whitespace();
                let method = first.next().unwrap_or_default().to_string();
                let path = first.next().unwrap_or_default().to_string();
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
                let body =
                    String::from_utf8_lossy(&buf[header_end..(header_end + len).min(buf.len())]).to_string();
                let request = MockRequest {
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
    Mock {
        base: format!("http://{addr}"),
        captured,
    }
}

fn models_body() -> String {
    json!({
        "object": "list",
        "data": [{
            "id": "deepseek-v4.1-flash",
            "name": "DeepSeek V4.1 Flash 1214",
            "recommended_api": "chat-completions",
            "api": {"chat-completions": {"base_url": "https://ignored/openai/v1"}},
            "limit": {"context": 1000000, "output": 384000},
            "capabilities": {"tools": {"supported": true}, "reasoning": {"supported": true, "effort": ["low", "high", "max"]}},
            "modalities": {"input": ["text"], "output": ["text"]},
            "cost": {"text": {"input": {"price": 0.15}, "output": {"price": 0.60}}}
        }, {
            "id": "grok-4.7",
            "name": "Grok 4.7",
            "recommended_api": "responses",
            "api": {"responses": {"base_url": "https://ignored/openai/v1"}},
            "limit": {"context": 500000, "output": 128000},
            "capabilities": {"tools": {"supported": true}, "reasoning": {"supported": true, "effort": ["low", "high"]}}
        }]
    })
    .to_string()
}

fn sse(lines: &[&str]) -> (u16, String, String) {
    let body: String = lines.iter().map(|l| format!("data: {l}\n\n")).collect();
    (200, "text/event-stream".into(), body)
}

fn tool_chunk(id: &str, name: &str, args: &str) -> String {
    json!({
        "choices": [{"delta": {"tool_calls": [{"index": 0, "id": id, "function": {"name": name, "arguments": args}}]}, "finish_reason": "tool_calls"}],
        "usage": {"prompt_tokens": 50, "completion_tokens": 8}
    })
    .to_string()
}

fn text_chunk(text: &str) -> String {
    json!({
        "choices": [{"delta": {"content": text}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 60, "completion_tokens": 6}
    })
    .to_string()
}

struct Workspace {
    _temp: tempfile::TempDir,
    home: PathBuf,
    cwd: PathBuf,
    config_dir: PathBuf,
}

impl Workspace {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let cwd = temp.path().join("ws");
        let config_dir = temp.path().join("xdg-config");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();
        Self {
            _temp: temp,
            home,
            cwd,
            config_dir,
        }
    }

    fn command(&self, args: &[&str], envs: &[(&str, &str)]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ocr"));
        cmd.args(args)
            .current_dir(&self.cwd)
            .env("OCR_HOME", &self.home)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.config_dir)
            .env("NO_COLOR", "1")
            .env_remove("OCR_API_KEY")
            .env_remove("OPENCODE_API_KEY")
            .env_remove("OPENCODE_GO_API_KEY")
            .env_remove("OCR_GO_BASE_URL")
            .env_remove("OCR_MEMORY_DATA_DIR")
            .env_remove("OCR_MODEL")
            .env_remove("OCR_AGENT")
            .env_remove("OCR_USER_NAME")
            .env_remove("OPENCODE_CONFIG_CONTENT")
            .env_remove("OCR_CONFIG_CONTENT")
            .env_remove("OPENAI_API_KEY")
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("GEMINI_API_KEY")
            .env_remove("GOOGLE_API_KEY")
            .env_remove("OPENROUTER_API_KEY")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in envs {
            cmd.env(key, value);
        }
        cmd
    }

    fn sessions_dir(&self) -> PathBuf {
        self.home.join("data/sessions")
    }
}

async fn run(mut cmd: Command) -> (i32, String, String) {
    let output = cmd.output().await.unwrap();
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
    )
}

async fn run_with_stdin(cmd: Command, input: &str) -> (i32, String, String) {
    use tokio::io::AsyncWriteExt as _;
    let mut cmd = cmd;
    cmd.stdin(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(input.as_bytes())
        .await
        .unwrap();
    drop(child.stdin.take());
    let output = child.wait_with_output().await.unwrap();
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
    )
}

#[tokio::test]
async fn version_help_agents_and_configurable_user_name() {
    let ws = Workspace::new();
    let (code, out, _) = run(ws.command(&["--version"], &[])).await;
    assert_eq!(code, 0);
    // Derived, never typed: a literal version here breaks on every bump
    // (see docs/versioning.md, "The version is derived, never typed").
    assert_eq!(out.trim(), format!("ocr {}", env!("CARGO_PKG_VERSION")));

    let (code, out, _) = run(ws.command(&["agents"], &[])).await;
    assert_eq!(code, 0);
    assert!(out.contains("Default agent: autopilot"), "{out}");
    assert!(
        out.contains("assistant addresses you as Cody Reichenbach"),
        "{out}"
    );
    assert!(
        out.contains("* autopilot") && out.contains("auto-approve"),
        "{out}"
    );
    for agent in [
        "plan", "build", "verify", "debug", "review", "release", "operate", "general", "explore",
    ] {
        assert!(
            out.contains(&format!(" {agent} ")),
            "missing agent {agent} in {out}"
        );
    }

    // Project config changes default agent and the name the AI uses for the user.
    std::fs::write(
        ws.cwd.join("opencode.json"),
        r#"{"default_agent":"build","user_name":"Ada Lovelace"}"#,
    )
    .unwrap();
    let (code, out, _) = run(ws.command(&["agents"], &[])).await;
    assert_eq!(code, 0);
    assert!(out.contains("Default agent: build"), "{out}");
    assert!(out.contains("assistant addresses you as Ada Lovelace"), "{out}");
    assert!(out.contains("* build"), "{out}");
    // No secret material is written by listing commands.
    assert!(!ws.home.join("data/auth.json").exists());
}

#[tokio::test]
async fn piped_output_closed_early_exits_without_broken_pipe_panic() {
    // More than a pipe buffer (>64 KiB) guarantees the writer blocks and then gets EPIPE
    // when the consumer closes early, exactly like `ocr models --json | head`.
    let mut items = Vec::new();
    for index in 0..1500 {
        items.push(json!({
            "id": format!("model-{index}"),
            "name": format!("Model {index} {}", "x".repeat(60)),
            "recommended_api": "chat-completions",
            "api": {"chat-completions": {}},
            "limit": {"context": 100000, "output": 10000},
            "capabilities": {"tools": {"supported": true}}
        }));
    }
    let body = json!({"object": "list", "data": items}).to_string();
    let mock = start_mock(Arc::new(move |req| {
        if req.path == "/v1/models" {
            (200, "application/json".into(), body.clone())
        } else {
            (404, "application/json".into(), "{}".into())
        }
    }))
    .await;
    let ws = Workspace::new();
    let mut child = ws
        .command(&["models", "--json"], &[("OCR_GO_BASE_URL", &mock.base)])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Close the read end after the child has started producing output.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    drop(child.stdout.take());
    let mut stderr_text = String::new();
    if let Some(mut stderr) = child.stderr.take() {
        let mut bytes = Vec::new();
        let _ = stderr.read_to_end(&mut bytes).await;
        stderr_text = String::from_utf8_lossy(&bytes).to_string();
    }
    let status = child.wait().await.unwrap();
    assert!(
        !stderr_text.contains("Broken pipe") && !stderr_text.contains("panicked"),
        "piped output must not panic: {stderr_text}"
    );
    assert_ne!(
        status.code(),
        Some(101),
        "Rust panic exit code observed: {stderr_text}"
    );
}

#[tokio::test]
async fn models_lists_live_mock_go_catalog_and_json() {
    let mock = start_mock(Arc::new(|req| {
        if req.path == "/v1/models" {
            (200, "application/json".into(), models_body())
        } else {
            (404, "application/json".into(), "{}".into())
        }
    }))
    .await;
    let ws = Workspace::new();
    let (code, out, err) = run(ws.command(
        &["models", "--provider", "opencode-go"],
        &[("OCR_GO_BASE_URL", &mock.base)],
    ))
    .await;
    assert_eq!(code, 0, "stderr: {err}");
    assert!(out.contains("opencode-go/deepseek-v4.1-flash"), "{out}");
    assert!(out.contains("[chat-completions]"), "{out}");
    assert!(out.contains("opencode-go/grok-4.7"), "{out}");
    assert!(out.contains("[responses]"), "{out}");
    assert!(!out.contains("text-embedding"), "{out}");

    let (code, out, _) = run(ws.command(
        &["models", "--provider", "opencode-go", "--json"],
        &[("OCR_GO_BASE_URL", &mock.base)],
    ))
    .await;
    assert_eq!(code, 0);
    let parsed: Value = serde_json::from_str(&out).unwrap();
    let ids: Vec<&str> = parsed["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert!(ids.contains(&"deepseek-v4.1-flash") && ids.contains(&"grok-4.7"));
    // Catalog is cached; a second call does not need the network (same base but cache hit).
    let cached = ws.home.join("cache/go-models.json");
    assert!(cached.is_file(), "catalog cache not written");
    let count = mock.captured.lock().unwrap().len();
    let (code, _, _) = run(ws.command(
        &["models", "--provider", "opencode-go", "--json"],
        &[("OCR_GO_BASE_URL", &mock.base)],
    ))
    .await;
    assert_eq!(code, 0);
    assert_eq!(
        mock.captured.lock().unwrap().len(),
        count,
        "fresh cache should avoid refetch"
    );
}

#[tokio::test]
async fn run_headless_executes_tool_and_session_commands_work() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_handler = calls.clone();
    let mock = start_mock(Arc::new(move |req| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/models") => (200, "application/json".into(), models_body()),
            ("POST", "/openai/v1/chat/completions") => {
                let n = calls_handler.fetch_add(1, Ordering::SeqCst);
                assert_eq!(req.header("authorization"), Some("Bearer test-go-key"));
                assert!(req.header("x-opencode-session").unwrap_or("").starts_with("ses_"));
                if n == 0 {
                    sse(&[
                        &tool_chunk(
                            "call_cli_1",
                            "write",
                            r#"{"path":"cli.txt","content":"written by ocr cli"}"#,
                        ),
                        "[DONE]",
                    ])
                } else {
                    sse(&[&text_chunk("Done via CLI, Cody Reichenbach."), "[DONE]"])
                }
            }
            _ => (404, "application/json".into(), "{}".into()),
        }
    }))
    .await;
    let ws = Workspace::new();
    let envs = [
        ("OCR_GO_BASE_URL", mock.base.as_str()),
        ("OPENCODE_API_KEY", "test-go-key"),
    ];
    let (code, out, err) = run(ws.command(&["run", "Create cli.txt"], &envs)).await;
    assert_eq!(code, 0, "stdout: {out}\nstderr: {err}");
    assert!(out.contains("Done via CLI, Cody Reichenbach."), "{out}");
    assert!(err.contains("[tool] write"), "{err}");
    assert!(err.contains("session: ses_"), "{err}");
    assert_eq!(
        std::fs::read_to_string(ws.cwd.join("cli.txt")).unwrap(),
        "written by ocr cli"
    );
    // Memory database exists outside the workspace.
    assert!(ws.home.join("data/memory/registry.db").is_file());
    assert!(
        !ws.cwd.join(".ocr").exists(),
        "OCR should not pollute the workspace unless tools write there"
    );

    // Session persisted with title derived from the prompt.
    let session_files: Vec<PathBuf> = std::fs::read_dir(ws.sessions_dir())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
        .collect();
    assert_eq!(session_files.len(), 1);
    let meta: Value = serde_json::from_str(&std::fs::read_to_string(&session_files[0]).unwrap()).unwrap();
    let id = meta["id"].as_str().unwrap().to_string();
    assert_eq!(meta["title"], "Create cli.txt");
    assert_eq!(meta["agent"], "autopilot");
    assert_eq!(meta["message_count"], 3);
    assert_eq!(meta["tokens"]["input_tokens"], 110);
    assert_eq!(meta["tokens"]["output_tokens"], 14);

    let (code, out, _) = run(ws.command(&["sessions", "list"], &[])).await;
    assert_eq!(code, 0);
    assert!(out.contains(&id) && out.contains("Create cli.txt"), "{out}");
    let (code, out, _) = run(ws.command(&["sessions", "show", &id], &[])).await;
    assert_eq!(code, 0);
    assert!(out.contains("written by ocr cli"), "{out}");
    assert!(out.contains("### Tool: `write`"), "{out}");
    let (code, out, _) = run(ws.command(&["sessions", "rename", &id, "Renamed", "session"], &[])).await;
    assert_eq!(code, 0);
    assert!(out.contains("Renamed"), "{out}");
    let export_path = ws.cwd.join("export.json");
    let (code, out, _) = run(ws.command(
        &[
            "sessions",
            "export",
            &id,
            "--format",
            "json",
            "--output",
            export_path.to_str().unwrap(),
        ],
        &[],
    ))
    .await;
    assert_eq!(code, 0, "{out}");
    let exported: Value = serde_json::from_str(&std::fs::read_to_string(&export_path).unwrap()).unwrap();
    assert_eq!(exported["meta"]["title"], "Renamed session");
    assert_eq!(exported["messages"].as_array().unwrap().len(), 3);
    assert!(exported["messages"][0]["parts"][0]["text"]
        .as_str()
        .unwrap()
        .contains("Create cli.txt"));
    // The first request body proved the prompt and memory digest were sent.
    let first_chat = mock
        .captured
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.path == "/openai/v1/chat/completions")
        .cloned()
        .unwrap();
    let first = first_chat.json();
    let system = first["messages"][0]["content"].as_str().unwrap();
    assert!(
        system.contains("Cody Reichenbach") && system.contains("MUST use the `memory` tool"),
        "{system}"
    );
    assert!(system.contains("<context key=\"ocr-memory\""), "{system}");

    let (code, out, _) = run(ws.command(&["stats"], &[])).await;
    assert_eq!(code, 0);
    assert!(out.contains("Sessions: 1"), "{out}");
    assert!(out.contains("Messages: 3"), "{out}");
    assert!(out.contains("opencode-go/deepseek-v4.1-flash"), "{out}");
    let (code, out, _) = run(ws.command(&["stats", "--json"], &[])).await;
    assert_eq!(code, 0);
    let stats: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(stats["sessions"], 1);
    assert_eq!(stats["tokens"]["input_tokens"], 110);

    let (code, _, _) = run(ws.command(&["sessions", "delete", &id], &[])).await;
    assert_eq!(code, 0);
    let (code, _, _) = run(ws.command(&["sessions", "delete", &id], &[])).await;
    assert_ne!(code, 0, "deleting a missing session should fail");
}

#[tokio::test]
async fn auth_device_oauth_login_list_status_logout_roundtrip() {
    let polls = Arc::new(AtomicUsize::new(0));
    let polls_handler = polls.clone();
    let mock = start_mock(Arc::new(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/console/auth/device/code") => {
            let body = req.json();
            assert_eq!(body["client_id"], "opencode-cli");
            assert_eq!(body["supports_org_scope"], true);
            let response = json!({
                "device_code": "device-abc",
                "user_code": "ABCD-EFGH",
                "verification_uri_complete": "/console/device?user_code=ABCD-EFGH",
                "expires_in": 600,
                "interval": 0
            });
            (200, "application/json".into(), response.to_string())
        }
        ("POST", "/console/auth/device/token") => {
            let body = req.json();
            assert_eq!(body["grant_type"], "urn:ietf:params:oauth:grant-type:device_code");
            assert_eq!(body["device_code"], "device-abc");
            assert_eq!(body["client_id"], "opencode-cli");
            let n = polls_handler.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                (200, "application/json".into(), json!({"error": "authorization_pending"}).to_string())
            } else {
                (
                    200,
                    "application/json".into(),
                    json!({"access_token": "acc-1", "refresh_token": "ref-1", "expires_in": 3600, "org_id": null}).to_string(),
                )
            }
        }
        ("GET", "/console/api/user") => {
            assert_eq!(req.header("authorization"), Some("Bearer acc-1"));
            (200, "application/json".into(), json!({"id": "u1", "email": "cody@example.com"}).to_string())
        }
        ("GET", "/console/api/orgs") => (
            200,
            "application/json".into(),
            json!([{"id": "org-z", "name": "Zebra"}, {"id": "org-a", "name": "Alpha"}]).to_string(),
        ),
        ("POST", "/console/auth/oauth/revoke") => {
            assert!(req.body.contains("token=ref-1"));
            assert!(req.body.contains("client_id=opencode-cli"));
            (200, "application/json".into(), "{}".into())
        }
        _ => (404, "application/json".into(), "{}".into()),
    }))
    .await;
    let ws = Workspace::new();
    let server = format!("{}/console", mock.base);
    let (code, out, err) = run(ws.command(
        &["auth", "login", "opencode", "--server", &server, "--no-browser"],
        &[],
    ))
    .await;
    assert_eq!(code, 0, "stdout: {out}\nstderr: {err}");
    assert!(
        out.contains("ABCD-EFGH") && out.contains("Logged in as cody@example.com"),
        "{out}"
    );
    assert!(out.contains("Alpha"), "{out}");

    let auth_path = ws.home.join("data/auth.json");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&auth_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "auth.json must be mode 0600");
    }
    let stored: Value = serde_json::from_str(&std::fs::read_to_string(&auth_path).unwrap()).unwrap();
    assert_eq!(stored["credentials"]["opencode"]["type"], "oauth");
    assert_eq!(stored["credentials"]["opencode"]["metadata"]["org_id"], "org-a");

    let (code, out, _) = run(ws.command(&["auth", "list"], &[])).await;
    assert_eq!(code, 0);
    assert!(
        out.contains("opencode") && out.contains("oauth") && out.contains("cody@example.com"),
        "{out}"
    );
    assert!(
        !out.contains("acc-1") && !out.contains("ref-1"),
        "secrets leaked in auth list: {out}"
    );
    let (code, out, _) = run(ws.command(&["auth", "status"], &[])).await;
    assert_eq!(code, 0);
    assert!(
        out.contains("OAuth device flow") && out.contains("Alpha"),
        "{out}"
    );
    assert!(!out.contains("acc-1"), "{out}");

    let (code, out, _) = run(ws.command(&["auth", "logout"], &[])).await;
    assert_eq!(code, 0);
    assert!(out.contains("Logged out of `opencode`"), "{out}");
    let stored: Value = serde_json::from_str(&std::fs::read_to_string(&auth_path).unwrap()).unwrap();
    assert!(stored["credentials"].get("opencode").is_none());
    let revoked = mock
        .captured
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.path == "/console/auth/oauth/revoke")
        .count();
    assert_eq!(revoked, 1);
    let (code, out, _) = run(ws.command(&["auth", "list"], &[])).await;
    assert_eq!(code, 0);
    assert!(out.contains("No credentials stored"), "{out}");
}

#[tokio::test]
async fn auth_key_login_usage_missing_login_and_token_refresh_on_run() {
    // Usage and chat endpoints share a mock; API key is read from piped stdin.
    let usage_auth = Arc::new(Mutex::new(String::new()));
    let usage_auth_handler = usage_auth.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_handler = calls.clone();
    let mock = start_mock(Arc::new(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/v1/models") => (200, "application/json".into(), models_body()),
        ("GET", "/go/v1/usage") => {
            *usage_auth_handler.lock().unwrap() = req.header("authorization").unwrap_or("").to_string();
            (
                200,
                "application/json".into(),
                json!({"usage": {"rolling": {"status": "ok", "percent": 12, "resetsAt": "2026-12-31T08:00:00Z"}, "weekly": {"status": "ok", "percent": 5, "resetsAt": "2027-01-05T00:00:00Z"}}}).to_string(),
            )
        }
        ("POST", "/openai/v1/chat/completions") => {
            calls_handler.fetch_add(1, Ordering::SeqCst);
            sse(&[&text_chunk("Hello from key login, Cody Reichenbach."), "[DONE]"])
        }
        _ => (404, "application/json".into(), "{}".into()),
    }))
    .await;
    let ws = Workspace::new();
    // Missing login: actionable error, no chat request.
    let envs = [("OCR_GO_BASE_URL", mock.base.as_str())];
    let (code, _, err) = run(ws.command(&["run", "hi"], &envs)).await;
    assert_ne!(code, 0);
    assert!(err.contains("ocr auth login opencode"), "{err}");
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // API key login via piped stdin.
    let (code, out, err) = run_with_stdin(
        ws.command(&["auth", "login", "opencode", "--key"], &[]),
        "sk-test-usage-key\n",
    )
    .await;
    assert_eq!(code, 0, "stdout: {out}\nstderr: {err}");
    assert!(out.contains("Stored API key for `opencode`"), "{out}");
    let auth_path = ws.home.join("data/auth.json");
    let stored = std::fs::read_to_string(&auth_path).unwrap();
    assert!(stored.contains("sk-test-usage-key"));
    assert!(!out.contains("sk-test-usage-key"), "secret echoed in output");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&auth_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    // Go usage uses the stored key with the configured Go root.
    let envs = [("OCR_GO_BASE_URL", format!("{}/go", mock.base))];
    let env_refs: Vec<(&str, &str)> = envs.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let (code, out, err) = run(ws.command(&["auth", "usage"], &env_refs)).await;
    assert_eq!(code, 0, "stdout: {out}\nstderr: {err}");
    assert!(
        out.contains("rolling") && out.contains("12%") && out.contains("weekly"),
        "{out}"
    );
    assert_eq!(*usage_auth.lock().unwrap(), "Bearer sk-test-usage-key");

    // A run with the stored key works with the default Go base when the env var is absent
    // only if we override it; use the mock with the unversioned base.
    let envs = [("OCR_GO_BASE_URL", mock.base.as_str())];
    let (code, out, err) = run(ws.command(&["run", "say hi"], &envs)).await;
    assert_eq!(code, 0, "stdout: {out}\nstderr: {err}");
    assert!(out.contains("Hello from key login, Cody Reichenbach."), "{out}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
