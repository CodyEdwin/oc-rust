//! OpenCode Console OAuth 2.0 device flow, refresh, revoke and usage.
//!
//! These are the same endpoints and payloads OpenCode itself uses:
//! `POST {server}/auth/device/code`, `POST {server}/auth/device/token`,
//! `GET {server}/api/user`, `GET {server}/api/orgs`, and
//! `POST {server}/auth/oauth/revoke`. Inference uses the resulting bearer token
//! with the Go base URL.

use crate::store::{AuthError, AuthStore};
use crate::types::{normalize_server, Credential, CredentialMetadata, ResolvedToken};
use chrono::Utc;
use ocr_config::paths::{DEFAULT_CONSOLE_URL, OAUTH_CLIENT_ID};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration;

/// Device authorization response returned by Console.
#[derive(Clone, Debug, Deserialize)]
pub struct DeviceCode {
    /// Opaque code polled at the token endpoint.
    pub device_code: String,
    /// Short code shown to the user.
    pub user_code: String,
    /// Verification URL including the user code when Console supplies it.
    pub verification_uri_complete: String,
    /// Lifetime in seconds.
    #[serde(default)]
    pub expires_in: Option<f64>,
    /// Minimum polling interval in seconds.
    #[serde(default)]
    pub interval: Option<f64>,
}

/// A started device login; pass this to [`wait_for_device_login`].
#[derive(Clone, Debug)]
pub struct DeviceLogin {
    /// Canonical Console server URL.
    pub server: String,
    /// OAuth client id (`opencode-cli`).
    pub client_id: String,
    /// Code and verification details to show the user.
    pub code: DeviceCode,
    /// Unix timestamp when this device code expires.
    pub expires_at: i64,
}

/// Parsed OAuth token response.
#[derive(Clone, Debug, Deserialize)]
pub struct OAuthToken {
    /// Access token.
    pub access_token: String,
    /// Rotated refresh token.
    pub refresh_token: String,
    /// Lifetime in seconds.
    pub expires_in: i64,
    /// Organization selected during authorization, when present.
    #[serde(default)]
    pub org_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TokenEnvelope {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
    org_id: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

impl TokenEnvelope {
    fn into_token(self) -> Result<OAuthToken, AuthError> {
        match (self.access_token, self.refresh_token) {
            (Some(access_token), Some(refresh_token)) => Ok(OAuthToken {
                access_token,
                refresh_token,
                expires_in: self.expires_in.unwrap_or(3600).max(1),
                org_id: self.org_id,
            }),
            (access, refresh) => Err(AuthError::InvalidResponse(format!(
                "token response missing fields (access={}, refresh={})",
                access.is_some(),
                refresh.is_some()
            ))),
        }
    }
}

#[derive(Debug, Deserialize)]
struct ConsoleUser {
    id: String,
    #[serde(default)]
    email: String,
}

#[derive(Clone, Debug, Deserialize)]
struct ConsoleOrg {
    id: String,
    #[serde(default)]
    name: String,
}

/// Begin a device authorization against OpenCode Console.
pub async fn start_device_login(
    client: &reqwest::Client,
    server: Option<&str>,
) -> Result<DeviceLogin, AuthError> {
    let server =
        normalize_server(server.unwrap_or(DEFAULT_CONSOLE_URL)).map_err(AuthError::InvalidResponse)?;
    let body = json!({ "client_id": OAUTH_CLIENT_ID, "supports_org_scope": true });
    let response = client
        .post(format!("{server}/auth/device/code"))
        .header("Accept", "application/json")
        .json(&body)
        .timeout(Duration::from_secs(20))
        .send()
        .await?;
    let status = response.status();
    let value: Value = response
        .json()
        .await
        .map_err(|e| AuthError::InvalidResponse(e.to_string()))?;
    if !status.is_success() {
        return Err(api_error(status.as_u16(), &value));
    }
    let mut code: DeviceCode = serde_json::from_value(value)
        .map_err(|e| AuthError::InvalidResponse(format!("device code response: {e}")))?;
    // Console returns a path such as `/console/device?user_code=...`; users need an absolute
    // URL, resolved against the server origin just like upstream's `new URL(value, server)`.
    code.verification_uri_complete = resolve_verification_url(&server, &code.verification_uri_complete);
    let lifetime = code
        .expires_in
        .filter(|v| *v > 0.0)
        .map(|v| v as i64)
        .unwrap_or(600)
        .min(3600);
    Ok(DeviceLogin {
        server,
        client_id: OAUTH_CLIENT_ID.to_string(),
        expires_at: Utc::now().timestamp() + lifetime,
        code,
    })
}

/// Poll the token endpoint until the user approves, denies or the code expires.
pub async fn wait_for_device_login(
    client: &reqwest::Client,
    login: &DeviceLogin,
) -> Result<Credential, AuthError> {
    let mut interval = login.code.interval.unwrap_or(5.0).clamp(0.0, 60.0);
    let token_url = format!("{}/auth/device/token", login.server);
    loop {
        if Utc::now().timestamp() >= login.expires_at {
            return Err(AuthError::InvalidResponse(
                "sign-in code expired; start again to get a new code (expired_token)".into(),
            ));
        }
        if interval > 0.0 {
            tokio::time::sleep(Duration::from_secs_f64(interval)).await;
        }
        let response = client
            .post(&token_url)
            .header("Accept", "application/json")
            .json(&json!({
                "grant_type": "urn:ietf:params:oauth:grant-type:device_code",
                "device_code": login.code.device_code,
                "client_id": login.client_id,
            }))
            .timeout(Duration::from_secs(20))
            .send()
            .await;
        let response = match response {
            Ok(response) => response,
            // Transient transport errors are retried with a modest backoff.
            Err(_) => {
                interval = (interval.max(1.0) * 2.0).min(30.0);
                continue;
            }
        };
        let status = response.status();
        if matches!(status.as_u16(), 408 | 429) || status.is_server_error() {
            if status.as_u16() == 429 {
                if let Some(retry) = response
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.trim().parse::<f64>().ok())
                {
                    interval = retry.clamp(1.0, 60.0);
                    continue;
                }
            }
            interval = (interval.max(1.0) * 2.0).min(60.0);
            continue;
        }
        let envelope: TokenEnvelope = response
            .json()
            .await
            .map_err(|e| AuthError::InvalidResponse(format!("device token response: {e}")))?;
        if let Some(error) = envelope.error.as_deref() {
            match error {
                "authorization_pending" => continue,
                "slow_down" => {
                    interval = (interval + 5.0).min(60.0);
                    continue;
                }
                "expired_token" => {
                    return Err(AuthError::InvalidResponse(
                        "sign-in code expired; start again to get a new code (expired_token)".into(),
                    ));
                }
                "access_denied" => {
                    return Err(AuthError::InvalidResponse(
                        "sign-in was denied in OpenCode Console (access_denied)".into(),
                    ));
                }
                _ => {
                    let detail = envelope
                        .error_description
                        .map(|d| format!("{error}: {d}"))
                        .unwrap_or_else(|| error.to_string());
                    return Err(AuthError::Api {
                        status: status.as_u16(),
                        message: detail,
                    });
                }
            }
        }
        if !status.is_success() {
            return Err(AuthError::Api {
                status: status.as_u16(),
                message: envelope.error.unwrap_or_else(|| "token request failed".into()),
            });
        }
        let token = envelope.into_token()?;
        return build_credential(client, &login.server, &login.client_id, token).await;
    }
}

/// Resolve the account and workspace, then build the stored OAuth credential.
async fn build_credential(
    client: &reqwest::Client,
    server: &str,
    client_id: &str,
    token: OAuthToken,
) -> Result<Credential, AuthError> {
    let user: ConsoleUser = get_json(
        client,
        &format!("{server}/api/user"),
        &token.access_token,
        "account",
    )
    .await?;
    let mut orgs: Vec<ConsoleOrg> = get_json(
        client,
        &format!("{server}/api/orgs"),
        &token.access_token,
        "organizations",
    )
    .await?;
    // Console may return null when the member has no organizations.
    orgs.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    let org = match token.org_id.as_deref() {
        Some(wanted) => Some(orgs.iter().find(|org| org.id == wanted).cloned().ok_or_else(|| {
            AuthError::InvalidResponse(format!("OpenCode organization not found: {wanted}"))
        })?),
        None => orgs.into_iter().next(),
    };
    Ok(Credential::OAuth {
        access: token.access_token,
        refresh: token.refresh_token,
        expires_at: Utc::now().timestamp() + token.expires_in,
        metadata: CredentialMetadata {
            server: Some(server.to_string()),
            client_id: Some(client_id.to_string()),
            org_id: org.as_ref().map(|o| o.id.clone()),
            org_name: org.as_ref().map(|o| {
                if o.name.is_empty() {
                    o.id.clone()
                } else {
                    o.name.clone()
                }
            }),
            email: Some(user.email),
            account_id: Some(user.id),
        },
    })
}

async fn get_json<T: for<'de> Deserialize<'de>>(
    client: &reqwest::Client,
    url: &str,
    token: &str,
    what: &str,
) -> Result<T, AuthError> {
    let response = client
        .get(url)
        .header("Accept", "application/json")
        .bearer_auth(token)
        .timeout(Duration::from_secs(15))
        .send()
        .await?;
    let status = response.status();
    let value: Value = response
        .json()
        .await
        .map_err(|e| AuthError::InvalidResponse(e.to_string()))?;
    if !status.is_success() {
        return Err(api_error(status.as_u16(), &value));
    }
    serde_json::from_value(value)
        .map_err(|e| AuthError::InvalidResponse(format!("Console {what} response: {e}")))
}

/// Refresh an OAuth access token, rotating the refresh token.
pub async fn refresh_oauth(
    client: &reqwest::Client,
    server: &str,
    client_id: &str,
    refresh_token: &str,
) -> Result<OAuthToken, AuthError> {
    let response = client
        .post(format!("{server}/auth/device/token"))
        .header("Accept", "application/json")
        .json(&json!({
            "grant_type": "refresh_token",
            "refresh_token": refresh_token,
            "client_id": client_id,
        }))
        .timeout(Duration::from_secs(20))
        .send()
        .await?;
    let status = response.status();
    let envelope: TokenEnvelope = response
        .json()
        .await
        .map_err(|e| AuthError::InvalidResponse(format!("refresh response: {e}")))?;
    if !status.is_success() {
        if envelope.error.as_deref() == Some("invalid_grant") {
            return Err(AuthError::SignedOut);
        }
        return Err(api_error(
            status.as_u16(),
            &json!({ "error": envelope.error, "error_description": envelope.error_description }),
        ));
    }
    envelope.into_token()
}

/// Turn a relative `verification_uri_complete` into an absolute URL (mirrors `new URL(value, server)`).
fn resolve_verification_url(server: &str, value: &str) -> String {
    if value.starts_with("https://") || value.starts_with("http://") {
        return value.to_string();
    }
    if let Some(scheme_end) = server.find("://") {
        let after_scheme = &server[scheme_end + 3..];
        let origin = match after_scheme.find('/') {
            Some(path_start) => &server[..scheme_end + 3 + path_start],
            None => server,
        };
        if value.starts_with('/') {
            return format!("{origin}{value}");
        }
        return format!(
            "{}/{}",
            server.trim_end_matches('/'),
            value.trim_start_matches('/')
        );
    }
    value.to_string()
}

/// Revoke an OAuth refresh token on Console. Also invalidates sessions issued from it.
pub async fn revoke_oauth(
    client: &reqwest::Client,
    server: &str,
    client_id: &str,
    credential: &Credential,
) -> Result<(), AuthError> {
    let Credential::OAuth { refresh, .. } = credential else {
        return Ok(());
    };
    let response = client
        .post(format!("{server}/auth/oauth/revoke"))
        .header("Accept", "application/json")
        .form(&[
            ("token", refresh.as_str()),
            ("token_type_hint", "refresh_token"),
            ("client_id", client_id),
        ])
        .timeout(Duration::from_secs(5))
        .send()
        .await?;
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    let value = response.json::<Value>().await.unwrap_or(Value::Null);
    Err(api_error(status.as_u16(), &value))
}

/// Fetch Go usage limits using the stored credential (refreshing it if necessary).
pub async fn fetch_go_usage(
    client: &reqwest::Client,
    store: &mut AuthStore,
    integration: &str,
    go_base: &str,
) -> Result<Value, AuthError> {
    let token: ResolvedToken = store.resolve_token(client, integration).await?;
    let url = format!("{}/v1/usage", go_base.trim_end_matches('/'));
    let mut request = client
        .get(url)
        .header("Accept", "application/json")
        .bearer_auth(&token.token);
    if let Some(org) = &token.org_id {
        request = request.header("x-org-id", org);
    }
    let response = request.timeout(Duration::from_secs(20)).send().await?;
    let status = response.status();
    let value: Value = response
        .json()
        .await
        .map_err(|e| AuthError::InvalidResponse(e.to_string()))?;
    if !status.is_success() {
        return Err(api_error(status.as_u16(), &value));
    }
    Ok(value)
}

fn api_error(status: u16, body: &Value) -> AuthError {
    let message = body
        .get("error_description")
        .and_then(Value::as_str)
        .or_else(|| body.get("error").and_then(Value::as_str))
        .or_else(|| body.get("message").and_then(Value::as_str))
        .map(str::to_string)
        .unwrap_or_else(|| body.to_string().chars().take(200).collect());
    AuthError::Api { status, message }
}

/// Serialize credentials for `ocr auth export` (contains secrets).
pub fn export_json(store: &AuthStore) -> Result<String, AuthError> {
    #[derive(Serialize)]
    struct Export<'a> {
        version: u32,
        credentials: &'a std::collections::BTreeMap<String, Credential>,
    }
    // Build a map view without cloning secrets through an intermediate string.
    let credentials: std::collections::BTreeMap<String, Credential> =
        store.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    serde_json::to_string_pretty(&Export {
        version: 1,
        credentials: &credentials,
    })
    .map_err(|e| AuthError::InvalidResponse(e.to_string()))
}
