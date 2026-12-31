//! End-to-end device OAuth tests against a local mock OpenCode Console.

use ocr_auth::{
    build_http_client, fetch_go_usage, start_device_login, wait_for_device_login, AuthError, AuthStore,
    Credential,
};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Clone, Debug)]
struct Captured {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl Captured {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
}

/// Minimal scripted HTTP/1.1 server: each request is routed through a closure.
async fn mock_server<F>(handler: F) -> (String, Arc<Mutex<Vec<Captured>>>)
where
    F: Fn(&Captured) -> (u16, String, String) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let captured_clone = captured.clone();
    let handler = Arc::new(handler);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let captured = captured_clone.clone();
            let handler = handler.clone();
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
                let request_line = lines.next().unwrap_or_default();
                let mut parts = request_line.split_whitespace();
                let method = parts.next().unwrap_or_default().to_string();
                let path = parts.next().unwrap_or_default().to_string();
                let mut headers = Vec::new();
                let mut content_length = 0usize;
                for line in lines {
                    if let Some((k, v)) = line.split_once(':') {
                        let k = k.trim().to_string();
                        let v = v.trim().to_string();
                        if k.eq_ignore_ascii_case("content-length") {
                            content_length = v.parse().unwrap_or(0);
                        }
                        headers.push((k, v));
                    }
                }
                while buf.len() < header_end + content_length {
                    let n = match stream.read(&mut tmp).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&tmp[..n]);
                }
                let body =
                    String::from_utf8_lossy(&buf[header_end..(header_end + content_length).min(buf.len())])
                        .to_string();
                let request = Captured {
                    method,
                    path,
                    headers,
                    body,
                };
                captured.lock().unwrap().push(request.clone());
                let (status, content_type, response_body) = handler(&request);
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

fn oauth_count(login: &ocr_auth::DeviceLogin) -> Value {
    json!({
        "device_code": login.code.device_code,
        "user_code": login.code.user_code,
        "verification_uri_complete": login.code.verification_uri_complete,
    })
}

#[tokio::test]
async fn device_login_polls_then_stores_oauth_credential_with_0600() {
    let polls = Arc::new(Mutex::new(VecDeque::from([
        json!({"error": "authorization_pending"}),
        json!({"access_token": "access-1", "refresh_token": "refresh-1", "expires_in": 3600, "org_id": null}),
    ])));
    let polls_handler = polls.clone();
    let (server, captured) = mock_server(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/auth/device/code") => {
            assert_eq!(
                req.json(),
                json!({"client_id": "opencode-cli", "supports_org_scope": true})
            );
            let body = json!({
                "device_code": "device-123",
                "user_code": "ABCD-EFGH",
                "verification_uri_complete": "/device?user_code=ABCD-EFGH",
                "expires_in": 600,
                "interval": 0
            });
            (200, "application/json".into(), body.to_string())
        }
        ("POST", "/auth/device/token") => {
            let body = polls_handler.lock().unwrap().pop_front().unwrap_or(json!({}));
            (200, "application/json".into(), body.to_string())
        }
        ("GET", "/api/user") => (
            200,
            "application/json".into(),
            json!({"id": "user-1", "email": "cody@example.com"}).to_string(),
        ),
        ("GET", "/api/orgs") => (
            200,
            "application/json".into(),
            json!([{"id": "org-z", "name": "Zebra"}, {"id": "org-a", "name": "Alpha"}]).to_string(),
        ),
        _ => (404, "application/json".into(), "{}".into()),
    })
    .await;

    let client = build_http_client();
    let login = start_device_login(&client, Some(&format!("{server}///")))
        .await
        .unwrap();
    assert_eq!(login.server, server);
    assert_eq!(login.code.user_code, "ABCD-EFGH");
    assert_eq!(
        login.code.verification_uri_complete,
        format!("{server}/device?user_code=ABCD-EFGH"),
        "relative Console verification paths must become absolute URLs"
    );
    assert_eq!(oauth_count(&login)["device_code"], "device-123");

    // Poll twice: pending then success; interval is zero in the mock.
    let credential = wait_for_device_login(&client, &login).await.unwrap();
    let Credential::OAuth {
        access,
        refresh,
        metadata,
        ..
    } = &credential
    else {
        panic!("expected OAuth credential");
    };
    assert_eq!(access, "access-1");
    assert_eq!(refresh, "refresh-1");
    assert_eq!(
        metadata.org_id.as_deref(),
        Some("org-a"),
        "default org is sorted by name"
    );
    assert_eq!(metadata.org_name.as_deref(), Some("Alpha"));
    assert_eq!(metadata.email.as_deref(), Some("cody@example.com"));
    assert_eq!(metadata.server.as_deref(), Some(server.as_str()));

    let temp = tempfile::tempdir().unwrap();
    let auth_path = temp.path().join("auth.json");
    let mut store = AuthStore::load(&auth_path).unwrap();
    store.set_credential("opencode", credential).unwrap();
    assert_eq!(
        store.credential("opencode"),
        Some(&store.credential("opencode").unwrap().clone())
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&auth_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    // A fresh store reads the credential back.
    let reloaded = AuthStore::load(&auth_path).unwrap();
    assert_eq!(reloaded.credential("opencode").unwrap().org_id(), Some("org-a"));

    let requests = captured.lock().unwrap().clone();
    let token_reqs: Vec<_> = requests
        .iter()
        .filter(|r| r.path == "/auth/device/token")
        .collect();
    assert_eq!(token_reqs.len(), 2);
    assert_eq!(
        token_reqs[0].json()["grant_type"],
        "urn:ietf:params:oauth:grant-type:device_code"
    );
    assert_eq!(token_reqs[0].json()["device_code"], "device-123");
    assert_eq!(token_reqs[0].json()["client_id"], "opencode-cli");
    let user_req = requests.iter().find(|r| r.path == "/api/user").unwrap();
    assert_eq!(user_req.header("authorization"), Some("Bearer access-1"));
}

#[tokio::test]
async fn device_login_honours_org_scope_and_rejects_unknown_org() {
    let (server, _captured) = mock_server(|req| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/auth/device/code") => (
            200,
            "application/json".into(),
            json!({"device_code": "d", "user_code": "U", "verification_uri_complete": "/device?u=U", "expires_in": 60, "interval": 0}).to_string(),
        ),
        ("POST", "/auth/device/token") => (
            200,
            "application/json".into(),
            json!({"access_token": "a", "refresh_token": "r", "expires_in": 60, "org_id": "org-missing"}).to_string(),
        ),
        ("GET", "/api/user") => (200, "application/json".into(), json!({"id": "u", "email": "u@example.com"}).to_string()),
        ("GET", "/api/orgs") => (200, "application/json".into(), json!([{"id": "org-a", "name": "Alpha"}]).to_string()),
        _ => (404, "application/json".into(), "{}".into()),
    })
    .await;
    let client = build_http_client();
    let login = start_device_login(&client, Some(&server)).await.unwrap();
    let err = wait_for_device_login(&client, &login).await.unwrap_err();
    assert!(err.to_string().contains("organization not found"), "{err}");
}

#[tokio::test]
async fn expired_access_token_refreshes_rotates_and_saves() {
    let (server, captured) = mock_server(|req| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/auth/device/token") => {
            assert_eq!(req.json()["grant_type"], "refresh_token");
            assert_eq!(req.json()["refresh_token"], "old-refresh");
            assert_eq!(req.json()["client_id"], "opencode-cli");
            (
                200,
                "application/json".into(),
                json!({"access_token": "new-access", "refresh_token": "new-refresh", "expires_in": 3600})
                    .to_string(),
            )
        }
        _ => (404, "application/json".into(), "{}".into()),
    })
    .await;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("auth.json");
    let mut store = AuthStore::load(&path).unwrap();
    store
        .set_credential(
            "opencode",
            Credential::OAuth {
                access: "old-access".into(),
                refresh: "old-refresh".into(),
                expires_at: chrono::Utc::now().timestamp() - 10,
                metadata: ocr_auth::CredentialMetadata {
                    server: Some(server.clone()),
                    client_id: Some("opencode-cli".into()),
                    org_id: Some("org-1".into()),
                    org_name: Some("Org One".into()),
                    ..Default::default()
                },
            },
        )
        .unwrap();
    let client = build_http_client();
    let token = store.resolve_token(&client, "opencode").await.unwrap();
    assert_eq!(token.token, "new-access");
    assert_eq!(token.org_id.as_deref(), Some("org-1"));
    let saved = AuthStore::load(&path).unwrap();
    let Credential::OAuth {
        access,
        refresh,
        metadata,
        ..
    } = saved.credential("opencode").unwrap()
    else {
        panic!("expected oauth")
    };
    assert_eq!(access, "new-access");
    assert_eq!(refresh, "new-refresh");
    assert_eq!(metadata.org_id.as_deref(), Some("org-1"));
    // The rotated token is persisted and no refresh happens while it is fresh.
    let token2 = store.resolve_token(&client, "opencode").await.unwrap();
    assert_eq!(token2.token, "new-access");
    assert_eq!(captured.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn invalid_grant_becomes_signed_out_and_api_keys_resolve() {
    let (server, _captured) = mock_server(|req| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/auth/device/token") => (
            400,
            "application/json".into(),
            json!({"error": "invalid_grant"}).to_string(),
        ),
        _ => (404, "application/json".into(), "{}".into()),
    })
    .await;
    let temp = tempfile::tempdir().unwrap();
    let mut store = AuthStore::load(temp.path().join("auth.json")).unwrap();
    store
        .set_api_key("opencode", "  my-go-key  ", Some(&server))
        .unwrap();
    let client = build_http_client();
    let token = store.resolve_token(&client, "opencode").await.unwrap();
    assert_eq!(token.token, "my-go-key");

    store
        .set_credential(
            "opencode",
            Credential::OAuth {
                access: "old".into(),
                refresh: "revoked".into(),
                expires_at: 0,
                metadata: ocr_auth::CredentialMetadata {
                    server: Some(server),
                    client_id: Some("opencode-cli".into()),
                    ..Default::default()
                },
            },
        )
        .unwrap();
    let err = store.resolve_token(&client, "opencode").await.unwrap_err();
    assert!(matches!(err, AuthError::SignedOut), "{err}");
}

#[tokio::test]
async fn logout_revokes_refresh_token_with_client_id_and_removes_local_credential() {
    let (server, captured) = mock_server(|req| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/auth/oauth/revoke") => (200, "application/json".into(), "{}".into()),
        _ => (404, "application/json".into(), "{}".into()),
    })
    .await;
    let temp = tempfile::tempdir().unwrap();
    let mut store = AuthStore::load(temp.path().join("auth.json")).unwrap();
    store
        .set_credential(
            "opencode",
            Credential::OAuth {
                access: "a".into(),
                refresh: "refresh-to-revoke".into(),
                expires_at: i64::MAX,
                metadata: ocr_auth::CredentialMetadata {
                    server: Some(server),
                    client_id: Some("opencode-cli".into()),
                    ..Default::default()
                },
            },
        )
        .unwrap();
    let client = build_http_client();
    assert!(store.logout(&client, "opencode").await.unwrap());
    assert!(store.credential("opencode").is_none());
    let requests = captured.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].header("content-type"),
        Some("application/x-www-form-urlencoded")
    );
    assert!(requests[0].body.contains("token=refresh-to-revoke"));
    assert!(requests[0].body.contains("token_type_hint=refresh_token"));
    assert!(requests[0].body.contains("client_id=opencode-cli"));
}

#[tokio::test]
async fn usage_endpoint_sends_bearer_and_org_header() {
    let (server, captured) = mock_server(|req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/go/v1/usage") => (
            200,
            "application/json".into(),
            json!({"usage": {"rolling": {"status": "ok", "percent": 12}}}).to_string(),
        ),
        _ => (404, "application/json".into(), "{}".into()),
    })
    .await;
    let temp = tempfile::tempdir().unwrap();
    let mut store = AuthStore::load(temp.path().join("auth.json")).unwrap();
    store
        .set_credential(
            "opencode",
            Credential::OAuth {
                access: "usage-token".into(),
                refresh: "r".into(),
                expires_at: i64::MAX,
                metadata: ocr_auth::CredentialMetadata {
                    server: Some(server.clone()),
                    org_id: Some("org-9".into()),
                    ..Default::default()
                },
            },
        )
        .unwrap();
    let client = build_http_client();
    let usage = fetch_go_usage(&client, &mut store, "opencode", &format!("{server}/go"))
        .await
        .unwrap();
    assert_eq!(usage["usage"]["rolling"]["percent"], 12);
    let requests = captured.lock().unwrap().clone();
    assert_eq!(requests[0].header("authorization"), Some("Bearer usage-token"));
    assert_eq!(requests[0].header("x-org-id"), Some("org-9"));
}
