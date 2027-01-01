//! Integration tests for every built-in tool and the permission gate.

use ocr_config::{Paths, PermissionAction, PermissionConfig, PermissionRule};
use ocr_memory::MemoryStore;
use ocr_tools::{resolve_in_workspace, AutoApprover, DenyApprover, ToolContext, ToolRegistry};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

struct Harness {
    _temp: tempfile::TempDir,
    workspace: std::path::PathBuf,
    memory: Arc<Mutex<MemoryStore>>,
    registry: ToolRegistry,
    http: reqwest::Client,
}

impl Harness {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        fs::create_dir_all(workspace.join("src")).unwrap();
        let paths = Paths {
            root: temp.path().join("home"),
            config_dir: temp.path().join("home/config"),
            data_dir: temp.path().join("home/data"),
            cache_dir: temp.path().join("home/cache"),
            legacy_config_dir: None,
            isolated: true,
        };
        let workspace = fs::canonicalize(&workspace).unwrap();
        let memory = Arc::new(Mutex::new(MemoryStore::open(&workspace, &paths).unwrap()));
        let registry = ToolRegistry::builtin(memory.clone(), &paths);
        Self {
            _temp: temp,
            workspace,
            memory,
            registry,
            http: reqwest::Client::new(),
        }
    }

    fn ctx<'a>(
        &'a self,
        permissions: &'a PermissionConfig,
        auto_approve: bool,
        approver: &'a dyn ocr_tools::Approver,
    ) -> ToolContext<'a> {
        ToolContext {
            workspace: &self.workspace,
            session_id: "ses_tools",
            memory: &self.memory,
            permissions,
            auto_approve,
            approver,
            http: &self.http,
            shell: "sh",
        }
    }
}

#[tokio::test]
async fn filesystem_tools_write_read_edit_glob_grep_list_and_todo() {
    let h = Harness::new();
    let permissions = PermissionConfig::with_defaults();
    let approver = AutoApprover;
    let ctx = h.ctx(&permissions, true, &approver);

    let written = h
        .registry
        .execute(
            "write",
            json!({"path": "src/main.rs", "content": "fn main() {\n    println!(\"hi\");\n}\n"}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(written.contains("Created src/main.rs"), "{written}");
    assert!(h.workspace.join("src/main.rs").is_file());

    // Overwriting and empty content work.
    h.registry
        .execute("write", json!({"path": "notes.txt", "content": ""}), &ctx)
        .await
        .unwrap();
    let read_empty = h
        .registry
        .execute("read", json!({"path": "notes.txt"}), &ctx)
        .await
        .unwrap();
    assert!(read_empty.contains("empty file"), "{read_empty}");

    let read = h
        .registry
        .execute(
            "read",
            json!({"path": "src/main.rs", "offset": 2, "limit": 1}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(read.contains("2|     println!(\"hi\");"), "{read}");
    assert!(read.contains("more lines; use offset=3"), "{read}");

    let edit = h
        .registry
        .execute(
            "edit",
            json!({"path": "src/main.rs", "oldString": "println!", "newString": "print!"}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(edit.contains("replaced 1 occurrence"), "{edit}");
    assert!(fs::read_to_string(h.workspace.join("src/main.rs"))
        .unwrap()
        .contains("print!"));

    // Ambiguous and missing edits fail with actionable messages.
    h.registry
        .execute("write", json!({"path": "dup.txt", "content": "foo foo"}), &ctx)
        .await
        .unwrap();
    let err = h
        .registry
        .execute(
            "edit",
            json!({"path": "dup.txt", "oldString": "foo", "newString": "bar"}),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("occurs 2 times"), "{err}");
    h.registry
        .execute(
            "edit",
            json!({"path": "dup.txt", "oldString": "foo", "newString": "bar", "replaceAll": true}),
            &ctx,
        )
        .await
        .unwrap();
    assert_eq!(
        fs::read_to_string(h.workspace.join("dup.txt")).unwrap(),
        "bar bar"
    );
    let err = h
        .registry
        .execute(
            "edit",
            json!({"path": "dup.txt", "oldString": "missing", "newString": "x"}),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("not found"), "{err}");
    // Empty oldString is rejected; empty newString deletes.
    assert!(h
        .registry
        .execute(
            "edit",
            json!({"path": "dup.txt", "oldString": "", "newString": "x"}),
            &ctx
        )
        .await
        .is_err());
    h.registry
        .execute(
            "edit",
            json!({"path": "dup.txt", "oldString": "bar bar", "newString": ""}),
            &ctx,
        )
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(h.workspace.join("dup.txt")).unwrap(), "");

    let glob = h
        .registry
        .execute("glob", json!({"pattern": "**/*.rs"}), &ctx)
        .await
        .unwrap();
    assert_eq!(glob.trim(), "src/main.rs");
    assert!(h
        .registry
        .execute("glob", json!({"pattern": "*.zzz"}), &ctx)
        .await
        .unwrap()
        .contains("No files matched"));
    assert!(h
        .registry
        .execute("glob", json!({"pattern": "[unclosed"}), &ctx)
        .await
        .is_err());

    let grep = h
        .registry
        .execute("grep", json!({"pattern": "print!", "include": "*.rs"}), &ctx)
        .await
        .unwrap();
    assert!(grep.contains("src/main.rs:2:"), "{grep}");
    let no = h
        .registry
        .execute("grep", json!({"pattern": "zzzz"}), &ctx)
        .await
        .unwrap();
    assert!(no.contains("No matches found"));
    assert!(h
        .registry
        .execute("grep", json!({"pattern": "("}), &ctx)
        .await
        .is_err());

    let list = h
        .registry
        .execute("list", json!({"path": "src"}), &ctx)
        .await
        .unwrap();
    assert_eq!(list.trim(), "src/main.rs");
    let list_root = h.registry.execute("list", json!({}), &ctx).await.unwrap();
    assert!(list_root.contains("src/"), "{list_root}");

    let todo = h
        .registry
        .execute(
            "todowrite",
            json!({"todos": [{"content": "write tests", "status": "in_progress", "priority": "high"}, {"content": "ship", "status": "pending"}]}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(todo.contains("0/2 completed"), "{todo}");
    assert!(todo.contains("[~] write tests (high)"), "{todo}");

    // Binary files are refused by read.
    fs::write(h.workspace.join("bin.dat"), [0u8, 1, 2, 3]).unwrap();
    assert!(h
        .registry
        .execute("read", json!({"path": "bin.dat"}), &ctx)
        .await
        .unwrap_err()
        .to_string()
        .contains("binary"));

    // Traversal and absolute escapes are blocked before any IO.
    let err = h
        .registry
        .execute("read", json!({"path": "../outside"}), &ctx)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("outside the workspace"), "{err}");
    assert!(resolve_in_workspace(&h.workspace, "/etc/passwd").is_err());
}

#[tokio::test]
async fn permissions_gate_ask_allow_deny_and_auto_approve() {
    let h = Harness::new();
    let mut permissions = PermissionConfig::with_defaults();
    // Allow write and read, deny rm, ask for other bash.
    permissions
        .rules
        .insert("write".into(), PermissionRule::Action(PermissionAction::Allow));
    let mut bash_patterns = BTreeMap::new();
    bash_patterns.insert("rm *".into(), PermissionAction::Deny);
    bash_patterns.insert("echo *".into(), PermissionAction::Allow);
    bash_patterns.insert("*".into(), PermissionAction::Ask);
    permissions
        .rules
        .insert("bash".into(), PermissionRule::Patterns(bash_patterns));

    let deny = DenyApprover;
    let ctx = h.ctx(&permissions, false, &deny);
    h.registry
        .execute("write", json!({"path": "a.txt", "content": "x"}), &ctx)
        .await
        .unwrap();
    // Ask with DenyApprover fails without running.
    let err = h
        .registry
        .execute("bash", json!({"command": "touch should-not-exist"}), &ctx)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("permission denied"), "{err}");
    assert!(!h.workspace.join("should-not-exist").exists());
    // Allowed pattern runs without asking.
    let out = h
        .registry
        .execute("bash", json!({"command": "echo allowed"}), &ctx)
        .await
        .unwrap();
    assert!(out.contains("allowed"), "{out}");
    // Explicit deny beats auto_approve.
    let auto = AutoApprover;
    let ctx_auto = h.ctx(&permissions, true, &auto);
    let err = h
        .registry
        .execute("bash", json!({"command": "rm -rf nothing"}), &ctx_auto)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("permission denied"), "{err}");
    // Ask becomes allow with auto_approve.
    let out = h
        .registry
        .execute("bash", json!({"command": "touch created"}), &ctx_auto)
        .await
        .unwrap();
    assert!(out.contains("exit_code: 0"), "{out}");
    assert!(h.workspace.join("created").exists());
    // Ask with interactive AutoApprover (auto_approve=false) is allowed via callback.
    let ctx_interactive = h.ctx(&permissions, false, &auto);
    h.registry
        .execute("bash", json!({"command": "touch interactive"}), &ctx_interactive)
        .await
        .unwrap();
    assert!(h.workspace.join("interactive").exists());
}

#[tokio::test]
async fn bash_reports_exit_codes_stderr_and_timeouts() {
    let h = Harness::new();
    let permissions = PermissionConfig::with_defaults();
    let auto = AutoApprover;
    let ctx = h.ctx(&permissions, true, &auto);
    let out = h
        .registry
        .execute("bash", json!({"command": "printf hello"}), &ctx)
        .await
        .unwrap();
    assert!(out.starts_with("exit_code: 0"), "{out}");
    assert!(out.contains("hello"), "{out}");
    let out = h
        .registry
        .execute("bash", json!({"command": "echo oops >&2; exit 7"}), &ctx)
        .await
        .unwrap();
    assert!(out.starts_with("exit_code: 7"), "{out}");
    assert!(out.contains("[stderr]") && out.contains("oops"), "{out}");
    let started = Instant::now();
    let out = h
        .registry
        .execute("bash", json!({"command": "sleep 3", "timeout": 1}), &ctx)
        .await
        .unwrap();
    assert!(out.contains("timed out after 1s"), "{out}");
    assert!(
        started.elapsed().as_secs_f64() < 2.2,
        "timeout took {:?}",
        started.elapsed()
    );
    // Output printed *before* the kill must survive the timeout instead of
    // collapsing to "(no output)" (Cody Reichenbach's report, 2027-01-01,
    // ~/rsh_issues.md issue 3).
    let out = h
        .registry
        .execute(
            "bash",
            json!({"command": "echo before-the-kill; sleep 5", "timeout": 1}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(out.contains("timed out after 1s"), "{out}");
    assert!(
        out.contains("before-the-kill"),
        "pre-timeout output is kept: {out}"
    );
    // Output is bounded.
    let out = h
        .registry
        .execute(
            "bash",
            json!({"command": "head -c 100000 /dev/zero | tr '\\0' 'x'"}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(out.contains("output truncated"), "large output was not truncated");
    assert!(out.chars().count() < 31_000);
}

#[tokio::test]
async fn bash_tool_uses_the_configured_shell_executable() {
    use std::os::unix::fs::PermissionsExt;

    let h = Harness::new();
    let permissions = PermissionConfig::with_defaults();
    let auto = AutoApprover;
    // A stand-in shell that records its argv and exits 3, so the test proves the
    // bash tool spawned *this* executable with `-c <command>` rather than `sh`.
    let fake = h.workspace.join("fake-rsh");
    std::fs::write(
        &fake,
        "#!/bin/sh\nprintf 'FAKE-SHELL %s|%s\\n' \"$1\" \"$2\"\nexit 3\n",
    )
    .unwrap();
    let mut mode = std::fs::metadata(&fake).unwrap().permissions();
    mode.set_mode(0o755);
    std::fs::set_permissions(&fake, mode).unwrap();

    let ctx = ToolContext {
        workspace: &h.workspace,
        session_id: "ses_tools",
        memory: &h.memory,
        permissions: &permissions,
        auto_approve: true,
        approver: &auto,
        http: &h.http,
        shell: fake.to_str().unwrap(),
    };
    let out = h
        .registry
        .execute("bash", json!({"command": "echo hi"}), &ctx)
        .await
        .unwrap();
    assert!(out.starts_with("exit_code: 3"), "{out}");
    assert!(out.contains("FAKE-SHELL -c|echo hi"), "{out}");
}

#[tokio::test]
async fn memory_tool_always_available_and_actions_work() {
    let h = Harness::new();
    let permissions = PermissionConfig::with_defaults();
    let auto = AutoApprover;
    let ctx = h.ctx(&permissions, false, &auto);
    assert!(h.registry.names().contains(&"memory"));
    let remembered = h
        .registry
        .execute("memory", json!({"action": "remember", "content": "Cody Reichenbach wants every AI to use memory", "kind": "preference", "tags": ["memory"], "pinned": true, "importance": 5}), &ctx)
        .await
        .unwrap();
    assert!(remembered.contains("Remembered"), "{remembered}");
    let id = remembered
        .lines()
        .nth(1)
        .unwrap()
        .trim_start_matches('[')
        .split(']')
        .next()
        .unwrap()
        .to_string();
    let recall = h
        .registry
        .execute("memory", json!({"action": "recall", "query": "memory"}), &ctx)
        .await
        .unwrap();
    assert!(recall.contains("Cody Reichenbach wants every AI"), "{recall}");
    let got = h
        .registry
        .execute("memory", json!({"action": "get", "id": id}), &ctx)
        .await
        .unwrap();
    assert!(got.contains("importance=5"), "{got}");
    let updated = h
        .registry
        .execute(
            "memory",
            json!({"action": "update", "id": id, "title": "Memory rule"}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(updated.contains("Memory rule"), "{updated}");
    let recap = h
        .registry
        .execute("memory", json!({"action": "recap"}), &ctx)
        .await
        .unwrap();
    assert!(recap.contains("<context key=\"ocr-memory\""), "{recap}");
    assert!(recap.contains("Memory rule"), "{recap}");
    let status = h
        .registry
        .execute("memory", json!({"action": "status"}), &ctx)
        .await
        .unwrap();
    assert!(status.contains("Memories: 1 active"), "{status}");
    let archived = h
        .registry
        .execute("memory", json!({"action": "archive", "id": id}), &ctx)
        .await
        .unwrap();
    assert!(archived.contains("ARCHIVED"), "{archived}");
    assert!(h
        .registry
        .execute("memory", json!({"action": "recall", "query": "memory"}), &ctx)
        .await
        .unwrap()
        .contains("No matching memories"));
    h.registry
        .execute("memory", json!({"action": "restore", "id": id}), &ctx)
        .await
        .unwrap();
    let sync = h
        .registry
        .execute("memory", json!({"action": "sync_lifecycle"}), &ctx)
        .await
        .unwrap();
    assert!(sync.contains("Lifecycle sync complete"), "{sync}");
    assert!(h
        .registry
        .execute("memory", json!({"action": "bogus"}), &ctx)
        .await
        .is_err());
    // Even explicit deny blocks memory at the permission layer; defaults allow it.
    assert_eq!(permissions.action("memory", "recall"), PermissionAction::Allow);
}

#[tokio::test]
async fn lifecycle_tool_persists_state_and_enforces_gates() {
    let h = Harness::new();
    let permissions = PermissionConfig::with_defaults();
    let auto = AutoApprover;
    let ctx = h.ctx(&permissions, false, &auto);
    let started = h
        .registry
        .execute(
            "lifecycle",
            json!({"action": "start", "goal": "Ship feature", "title": "Feature"}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(started.contains("Started lifecycle run"), "{started}");
    assert!(h
        .registry
        .execute("lifecycle", json!({"action": "advance"}), &ctx)
        .await
        .is_err());
    h.registry
        .execute(
            "lifecycle",
            json!({"action": "plan", "brief": "b", "summary": "s", "criteria": ["passes"], "tasks": [{"title": "impl", "detail": "code"}, "tests"]}),
            &ctx,
        )
        .await
        .unwrap();
    let advanced = h
        .registry
        .execute("lifecycle", json!({"action": "advance"}), &ctx)
        .await
        .unwrap();
    assert!(advanced.contains("plan -> build"), "{advanced}");
    let status = h
        .registry
        .execute("lifecycle", json!({"action": "status"}), &ctx)
        .await
        .unwrap();
    assert!(status.contains("Phase: build"), "{status}");
    assert!(h.workspace.join(".ocr/lifecycle/current").is_file());
}

#[tokio::test]
async fn webfetch_fetches_and_strips_html() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 2048];
        let _ = stream.read(&mut buf).await;
        let body = "<html><body><h1>Title</h1><script>bad()</script><p>Hello &amp; bye</p></body></html>";
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes()).await;
    });
    let h = Harness::new();
    let permissions = PermissionConfig::with_defaults();
    let auto = AutoApprover;
    let ctx = h.ctx(&permissions, true, &auto);
    let out = h
        .registry
        .execute("webfetch", json!({"url": format!("http://{addr}/")}), &ctx)
        .await
        .unwrap();
    assert!(out.contains("Content-Type: text/html"), "{out}");
    assert!(out.contains("Title") && out.contains("Hello & bye"), "{out}");
    assert!(!out.contains("<h1>") && !out.contains("bad()"), "{out}");
    let err = h
        .registry
        .execute("webfetch", json!({"url": "file:///etc/passwd"}), &ctx)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("http and https"), "{err}");
    // Default permission asks for webfetch; DenyApprover blocks it.
    let deny = DenyApprover;
    let ctx_deny = h.ctx(&permissions, false, &deny);
    assert!(h
        .registry
        .execute("webfetch", json!({"url": format!("http://{addr}/")}), &ctx_deny)
        .await
        .is_err());
}

#[tokio::test]
async fn issue_tool_reports_lists_updates_and_persists_across_sessions() {
    let h = Harness::new();
    let permissions = PermissionConfig::with_defaults();
    let auto = AutoApprover;
    let ctx = h.ctx(&permissions, true, &auto);

    // Report an upstream OpenCode problem.
    let out = h
        .registry
        .execute(
            "issue",
            json!({
                "action": "report",
                "title": "TUI closes when the event stream ends",
                "detail": "Upstream app.tsx exits on None from the event stream.",
                "kind": "bug",
                "reference": "packages/tui/src/app.tsx"
            }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(out.contains("oc_0001"), "{out}");
    assert!(out.contains("TUI closes when the event stream ends"), "{out}");

    // Re-reporting the same title dedupes instead of spamming the log.
    let dup = h
        .registry
        .execute(
            "issue",
            json!({"action": "report", "title": "TUI closes when the event stream ends"}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(dup.contains("oc_0001"), "{dup}");

    // List shows the open issue.
    let list = h
        .registry
        .execute("issue", json!({"action": "list"}), &ctx)
        .await
        .unwrap();
    assert!(list.contains("oc_0001"), "{list}");

    // Resolve then reopen.
    let resolved = h
        .registry
        .execute(
            "issue",
            json!({"action": "resolve", "id": "oc_0001", "note": "fixed in 582f8f7"}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(resolved.contains("resolved"), "{resolved}");
    let reopened = h
        .registry
        .execute("issue", json!({"action": "reopen", "id": "oc_0001"}), &ctx)
        .await
        .unwrap();
    assert!(reopened.contains("open"), "{reopened}");

    // The store persisted to <data_dir>/issues.json (harness Paths point at temp).
    let persisted = h.workspace.parent().unwrap().join("home/data/issues.json");
    assert!(persisted.is_file(), "issues.json not written at {persisted:?}");
    let body = fs::read_to_string(&persisted).unwrap();
    assert!(body.contains("oc_0001"), "{body}");
}

/// The five file tools must agree about the workspace boundary: a path Cody
/// Reichenbach names outright (absolute or `~/…`) resolves for `read`, `grep`
/// and `glob` just as it already did for `write`/`edit`, so a session can read
/// back `~/ocr_issues.md` with the normal tools instead of a shell heredoc.
/// A relative climb out of the workspace is still refused everywhere.
#[tokio::test]
async fn read_grep_and_glob_accept_an_explicit_outside_path() {
    let h = Harness::new();
    let permissions = PermissionConfig::with_defaults();
    let approver = AutoApprover;
    let ctx = h.ctx(&permissions, true, &approver);

    // A file outside the workspace, named by absolute path (like ~/ocr_issues.md).
    let outside_dir = h.workspace.parent().unwrap().join("elsewhere");
    fs::create_dir_all(&outside_dir).unwrap();
    let outside = outside_dir.join("ocr_issues.md");
    fs::write(&outside, "# issues\n\n## the read side refused this\n").unwrap();
    let absolute = outside.to_str().unwrap().to_string();

    let read = h
        .registry
        .execute("read", json!({"path": absolute}), &ctx)
        .await
        .unwrap_or_else(|e| panic!("read of an explicit absolute path must work: {e}"));
    assert!(
        read.contains("the read side refused this"),
        "read returned: {read}"
    );

    let grep = h
        .registry
        .execute("grep", json!({"pattern": "read side", "path": absolute}), &ctx)
        .await
        .unwrap_or_else(|e| panic!("grep on an explicit absolute path must work: {e}"));
    assert!(grep.contains("read side"), "grep returned: {grep}");

    let glob = h
        .registry
        .execute(
            "glob",
            json!({"pattern": "ocr_issues.md", "path": absolute}),
            &ctx,
        )
        .await
        .unwrap_or_else(|e| panic!("glob on an explicit absolute path must work: {e}"));
    assert!(glob.contains("ocr_issues.md"), "glob returned: {glob}");

    // The write side keeps behaving the same way, so the policy is uniform.
    let written = h
        .registry
        .execute(
            "write",
            json!({"path": absolute, "content": "# issues\n\n## rewritten\n"}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(written.contains("ocr_issues.md"), "write returned: {written}");
    let reread = h
        .registry
        .execute("read", json!({"path": absolute}), &ctx)
        .await
        .unwrap();
    assert!(reread.contains("## rewritten"), "reread returned: {reread}");

    // A relative escalation out of the workspace is still refused.
    let denied = h
        .registry
        .execute("read", json!({"path": "../elsewhere/ocr_issues.md"}), &ctx)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        denied.contains("outside the workspace"),
        "a relative climb must still be refused: {denied}"
    );
}

/// `issue(action=list)` must stay well under the tool-output cap even with a
/// large tracker: one summary line per issue plus a `show` pointer, never the
/// full detail bodies that used to get cut mid-entry
/// (Cody Reichenbach's report, 2027-01-01, ~/ocr_issues.md item 2).
#[tokio::test]
async fn issue_list_summarises_many_issues_within_the_output_budget() {
    let h = Harness::new();
    let permissions = PermissionConfig::with_defaults();
    let auto = AutoApprover;
    let ctx = h.ctx(&permissions, true, &auto);

    // 60 issues, each with a fat detail body that a full render would dump.
    let big_detail = "reproduced on every start ".repeat(60);
    for index in 0..60 {
        h.registry
            .execute(
                "issue",
                json!({
                    "action": "report",
                    "title": format!("issue number {index} about upstream behaviour"),
                    "detail": big_detail,
                    "kind": "bug",
                    "reference": "packages/tui/src/app.tsx"
                }),
                &ctx,
            )
            .await
            .unwrap();
    }

    let list = h
        .registry
        .execute("issue", json!({"action": "list"}), &ctx)
        .await
        .unwrap();
    assert!(
        list.chars().count() < ocr_tools::MAX_TOOL_OUTPUT_CHARS,
        "list must stay under the output cap: {} chars",
        list.chars().count()
    );
    assert!(
        !list.contains("reproduced on every start"),
        "list must not dump detail bodies: {list}"
    );
    assert!(
        list.contains("action=show"),
        "list must point at show for detail: {list}"
    );
    assert_eq!(
        list.lines().filter(|l| l.starts_with("oc_")).count(),
        40,
        "default limit is 40 summary lines: {list}"
    );

    // `show` still returns the full detail for one issue.
    let shown = h
        .registry
        .execute("issue", json!({"action": "show", "id": "oc_0001"}), &ctx)
        .await
        .unwrap();
    assert!(
        shown.contains("reproduced on every start"),
        "show must return the detail body"
    );

    // A smaller limit is honoured.
    let limited = h
        .registry
        .execute("issue", json!({"action": "list", "limit": 5}), &ctx)
        .await
        .unwrap();
    assert_eq!(
        limited.lines().filter(|l| l.starts_with("oc_")).count(),
        5,
        "limit is honoured: {limited}"
    );
}

/// The shell tool must give a Rust-only project a working `cargo`, and a POSIX
/// `env` even when `$SHELL` ships a shadowing builtin (rsh prints the whole
/// environment as ONE JSON line). (Cody Reichenbach's report, 2027-01-01,
/// ~/ocr_issues.md.)
#[tokio::test]
async fn shell_tool_finds_cargo_and_gives_a_posix_env() {
    let h = Harness::new();
    let permissions = PermissionConfig::with_defaults();
    let auto = AutoApprover;
    let ctx = h.ctx(&permissions, true, &auto);

    // `cargo` must resolve when the machine actually has a toolchain, which is
    // the whole point: the project is Rust-only and the shell tool runs `<shell> -c`.
    let cargo = h
        .registry
        .execute(
            "shell",
            json!({"command": "command -v cargo || echo NO_CARGO"}),
            &ctx,
        )
        .await
        .unwrap();
    let has_toolchain = std::env::var_os("HOME")
        .map(|home| std::path::PathBuf::from(home).join(".cargo/bin"))
        .map(|dir| dir.is_dir())
        .unwrap_or(false);
    if has_toolchain {
        assert!(
            !cargo.contains("NO_CARGO"),
            "cargo must resolve through the shell tool: {cargo}"
        );
    }

    // `env` must print one KEY=value per line, not one JSON blob.
    if std::path::Path::new("/usr/bin/env").exists() {
        let env = h
            .registry
            .execute("shell", json!({"command": "env | wc -l"}), &ctx)
            .await
            .unwrap();
        let lines: usize = env.lines().find_map(|l| l.trim().parse().ok()).unwrap_or(0);
        assert!(lines > 1, "`env` must print one KEY=value per line: {env}");
        let path = h
            .registry
            .execute("shell", json!({"command": "env | grep -c '^PATH='"}), &ctx)
            .await
            .unwrap();
        assert!(
            path.lines().any(|l| l.trim() == "1"),
            "`env | grep '^PATH='` must match over a non-zero stdin: {path}"
        );
    }
}
