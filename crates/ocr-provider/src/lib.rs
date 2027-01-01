//! Model catalog and streaming inference clients for `ocr`.
//!
//! One `ProviderClient` routes each model to its protocol:
//! - OpenAI Chat Completions
//! - OpenAI Responses
//! - Anthropic Messages
//! - Google Gemini `streamGenerateContent`
//!
//! For OpenCode Go models, protocol base URLs derive from the configurable Go
//! root (`OCR_GO_BASE_URL` or `provider.opencode-go.options.baseURL`), and every
//! request carries stable per-session headers (`x-opencode-session`).

pub mod catalog;
pub mod chat;
pub mod gemini;
pub mod messages;
pub mod responses;
pub mod sse;
pub mod types;

pub use catalog::{default_provider_base, fallback_go_catalog, load_go_catalog, parse_go_catalog, Catalog};
pub use types::{
    ChatRequest, Model, Protocol, ProviderMessage, Role, StreamEvent, ToolCall, ToolSpec, Usage,
};

use crate::catalog::static_models;
use crate::sse::SseDecoder;
use futures_util::stream::{self, BoxStream};
use futures_util::StreamExt;
use ocr_auth::{AuthError, AuthStore, ResolvedToken, TokenSource};
use ocr_config::paths::DEFAULT_GO_BASE_URL;
use ocr_config::{Config, Paths};
use serde_json::Value;
use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

/// Errors from catalog loading, authentication and streaming.
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    /// Network/HTTP transport failure.
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    /// Credential storage or OAuth refresh failure.
    #[error(transparent)]
    Auth(#[from] AuthError),
    /// No usable credential for a provider.
    #[error("{0}")]
    NotAuthenticated(String),
    /// Non-success HTTP status with server message.
    #[error("provider API error ({status}): {message}")]
    Api {
        /// HTTP status.
        status: u16,
        /// Extracted error message.
        message: String,
    },
    /// Invalid or failed stream payload.
    #[error("stream error: {0}")]
    Stream(String),
    /// Configured model reference could not be resolved.
    #[error("unknown model `{0}`; run `ocr models` to see available models")]
    UnknownModel(String),
}

/// Boxed stream of normalized events.
pub type ProviderStream =
    Pin<Box<dyn futures_util::Stream<Item = Result<StreamEvent, ProviderError>> + Send>>;

/// Resolved authentication material for one request.
#[derive(Clone, Debug)]
struct AuthMaterial {
    token: String,
    org_id: Option<String>,
    oauth: bool,
}

/// Provider router and HTTP client shared by CLI, TUI and tests.
#[derive(Clone)]
pub struct ProviderClient {
    http: reqwest::Client,
    auth: Arc<Mutex<AuthStore>>,
    config: Arc<Config>,
    paths: Paths,
    go_base: String,
    max_retries: usize,
}

impl ProviderClient {
    /// Create a client. `go_base` comes from `OCR_GO_BASE_URL`, config or the default.
    pub fn new(
        http: reqwest::Client,
        auth: Arc<Mutex<AuthStore>>,
        config: Arc<Config>,
        paths: Paths,
    ) -> Self {
        let go_base = resolve_go_base(&config);
        Self {
            http,
            auth,
            config,
            paths,
            go_base,
            max_retries: 3,
        }
    }

    /// Override the Go root (used by tests and embedders).
    pub fn with_go_base(mut self, base: impl Into<String>) -> Self {
        self.go_base = normalize_go_root(&base.into());
        self
    }

    /// Override retry count for transient request failures.
    pub fn with_max_retries(mut self, retries: usize) -> Self {
        self.max_retries = retries;
        self
    }

    /// Configured OpenCode Go root, without protocol suffix.
    pub fn go_base(&self) -> &str {
        &self.go_base
    }

    /// Shared HTTP client.
    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    /// Load the Go catalog and static provider models.
    pub async fn catalog(&self, refresh: bool) -> Catalog {
        let (go_models, mut warnings) = self.load_go(refresh).await;
        let mut models = go_models;
        models.extend(static_models(&self.config));
        Catalog {
            models,
            warnings: std::mem::take(&mut warnings),
        }
    }

    /// Resolve a model reference against the loaded catalog.
    pub async fn resolve_model(&self, reference: &str, refresh: bool) -> Result<Model, ProviderError> {
        let catalog = self.catalog(refresh).await;
        catalog
            .resolve(reference)
            .cloned()
            .ok_or_else(|| ProviderError::UnknownModel(reference.to_string()))
    }

    async fn load_go(&self, refresh: bool) -> (Vec<Model>, Vec<String>) {
        let url = format!("{}/v1/models", self.go_base);
        let http = self.http.clone();
        let optional_auth = self.optional_go_auth().await;
        let fetch = async move {
            let mut request = http
                .get(&url)
                .header("Accept", "application/json")
                .timeout(Duration::from_secs(20));
            if let Some(auth) = optional_auth {
                request = request.bearer_auth(&auth.token);
                if let Some(org) = &auth.org_id {
                    request = request.header("x-org-id", org);
                }
            }
            let response = request.send().await?;
            let status = response.status();
            let value: Value = response
                .json()
                .await
                .map_err(|e| ProviderError::Stream(format!("catalog JSON: {e}")))?;
            if !status.is_success() {
                return Err(ProviderError::Api {
                    status: status.as_u16(),
                    message: error_from_value(&value),
                });
            }
            Ok(value)
        };
        load_go_catalog(&self.go_base, &self.paths.go_models_cache(), refresh, fetch).await
    }

    /// Best-effort auth for the public catalog (so signed-in workspaces see their models).
    async fn optional_go_auth(&self) -> Option<AuthMaterial> {
        if let Some(key) = env_key("opencode-go") {
            return Some(AuthMaterial {
                token: key,
                org_id: None,
                oauth: false,
            });
        }
        let mut store = self.auth.lock().await;
        // No credential stored means this is an anonymous catalog fetch.
        store.credential("opencode")?;
        match store.resolve_token(&self.http, "opencode").await {
            Ok(resolved) => Some(AuthMaterial {
                token: resolved.token,
                org_id: resolved.org_id,
                oauth: resolved.source == TokenSource::OAuth,
            }),
            Err(_) => None,
        }
    }

    /// Resolve credentials for a provider, refreshing OAuth where needed.
    async fn auth_for(&self, provider: &str) -> Result<AuthMaterial, ProviderError> {
        if let Some(key) = self
            .config
            .provider
            .get(provider)
            .and_then(|p| p.effective_api_key())
            .map(str::to_string)
        {
            return Ok(AuthMaterial {
                token: key,
                org_id: None,
                oauth: false,
            });
        }
        if provider == "opencode-go" {
            // Precedence: an explicitly stored credential (the result of
            // `ocr auth login opencode`) always wins over an ambient
            // `OPENCODE_API_KEY`. Otherwise a stray env var in the shell would
            // silently bill a different account than the signed-in one — and
            // tests that store a credential would hit a real account.
            let mut store = self.auth.lock().await;
            match store.resolve_token(&self.http, "opencode").await {
                Ok(resolved) => return Ok(from_resolved(resolved)),
                Err(AuthError::NotLoggedIn(_)) => {}
                Err(error) => return Err(error.into()),
            }
            // No stored credential: fall back to the env key.
            if let Some(key) = env_key(provider) {
                return Ok(AuthMaterial {
                    token: key,
                    org_id: None,
                    oauth: false,
                });
            }
            return Err(ProviderError::NotAuthenticated(
                "OpenCode Go is not connected. Run `ocr auth login opencode` to use your Go subscription, or set OPENCODE_API_KEY."
                    .to_string(),
            ));
        }
        // Stored credential first (same precedence as the Go branch), env key as fallback.
        let mut store = self.auth.lock().await;
        if let Ok(resolved) = store.resolve_token(&self.http, provider).await {
            return Ok(from_resolved(resolved));
        }
        drop(store);
        if let Some(key) = env_key(provider) {
            return Ok(AuthMaterial {
                token: key,
                org_id: None,
                oauth: false,
            });
        }
        Err(ProviderError::NotAuthenticated(format!(
            "provider `{provider}` is not authenticated; set its API key env var, add provider.{provider}.apiKey, or run `ocr auth login {provider} --key`"
        )))
    }

    fn endpoint(&self, model: &Model) -> String {
        let base = model.base_url.trim_end_matches('/');
        match model.protocol {
            Protocol::ChatCompletions => format!("{base}/chat/completions"),
            Protocol::Responses => format!("{base}/responses"),
            Protocol::Messages => format!("{base}/messages"),
            Protocol::GenerateContent => {
                format!(
                    "{base}/models/{}:streamGenerateContent?alt=sse",
                    encode_path_segment(&model.id)
                )
            }
        }
    }

    /// Start a streaming generation request. Retries transient failures before the stream starts.
    pub async fn stream(&self, req: ChatRequest) -> Result<ProviderStream, ProviderError> {
        let auth = self.auth_for(&req.model.provider).await?;
        let endpoint = self.endpoint(&req.model);
        let body = match req.model.protocol {
            Protocol::ChatCompletions => chat::build_body(&req),
            Protocol::Responses => responses::build_body(&req),
            Protocol::Messages => messages::build_body(&req),
            Protocol::GenerateContent => gemini::build_body(&req),
        };

        let mut attempt = 0usize;
        loop {
            let mut builder = self
                .http
                .post(&endpoint)
                .header("Accept", "text/event-stream")
                .header("x-opencode-session", &req.session_id)
                .header("x-opencode-session-id", &req.session_id)
                .header("x-session-affinity", &req.session_id)
                .header("X-Session-Id", &req.session_id);
            builder = self.apply_auth(builder, &req.model, &auth);
            if req.model.provider == "openrouter" {
                builder = builder.header("X-Title", "ocr");
            }
            let response = builder.json(&body).send().await;
            match response {
                Ok(response) if response.status().is_success() => {
                    let parser: Box<dyn ProtocolParser + Send> = match req.model.protocol {
                        Protocol::ChatCompletions => Box::new(chat::ChatParser::new()),
                        Protocol::Responses => Box::new(responses::ResponsesParser::new()),
                        Protocol::Messages => Box::new(messages::MessagesParser::new()),
                        Protocol::GenerateContent => Box::new(gemini::GeminiParser::new()),
                    };
                    return Ok(make_stream(response.bytes_stream().boxed(), parser));
                }
                Ok(response)
                    if retryable_status(response.status().as_u16()) && attempt < self.max_retries =>
                {
                    let retry_after = response
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.trim().parse::<u64>().ok());
                    let _ = response.bytes().await;
                    attempt += 1;
                    tokio::time::sleep(retry_delay(attempt, retry_after)).await;
                }
                Ok(response) => {
                    let status = response.status().as_u16();
                    let text = response.text().await.unwrap_or_default();
                    let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                    let message = if value.is_null() {
                        let trimmed = text.trim();
                        if trimmed.is_empty() {
                            format!("HTTP {status}")
                        } else {
                            trimmed.chars().take(400).collect()
                        }
                    } else {
                        error_from_value(&value)
                    };
                    return Err(ProviderError::Api { status, message });
                }
                Err(error)
                    if attempt < self.max_retries
                        && (error.is_connect() || error.is_timeout() || error.is_request()) =>
                {
                    attempt += 1;
                    tokio::time::sleep(retry_delay(attempt, None)).await;
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    fn apply_auth(
        &self,
        mut builder: reqwest::RequestBuilder,
        model: &Model,
        auth: &AuthMaterial,
    ) -> reqwest::RequestBuilder {
        if model.provider == "opencode-go" {
            builder = builder.bearer_auth(&auth.token);
            if let Some(org) = &auth.org_id {
                builder = builder.header("x-org-id", org);
            }
            if model.protocol == Protocol::Messages {
                builder = builder.header("anthropic-version", "2023-06-01");
            }
            return builder;
        }
        match model.protocol {
            Protocol::Messages => {
                if auth.oauth {
                    builder = builder.bearer_auth(&auth.token);
                } else {
                    builder = builder.header("x-api-key", &auth.token);
                }
                builder.header("anthropic-version", "2023-06-01")
            }
            Protocol::GenerateContent => builder.header("x-goog-api-key", &auth.token),
            _ => builder.bearer_auth(&auth.token),
        }
    }

    /// Fetch Go usage limits with the same credentials used for inference.
    pub async fn go_usage(&self) -> Result<Value, ProviderError> {
        let auth = self.auth_for("opencode-go").await?;
        let mut request = self
            .http
            .get(format!("{}/v1/usage", self.go_base))
            .header("Accept", "application/json")
            .bearer_auth(&auth.token)
            .timeout(Duration::from_secs(20));
        if let Some(org) = &auth.org_id {
            request = request.header("x-org-id", org);
        }
        let response = request.send().await?;
        let status = response.status();
        let value: Value = response
            .json()
            .await
            .map_err(|e| ProviderError::Stream(format!("usage JSON: {e}")))?;
        if !status.is_success() {
            return Err(ProviderError::Api {
                status: status.as_u16(),
                message: error_from_value(&value),
            });
        }
        Ok(value)
    }
}

fn from_resolved(resolved: ResolvedToken) -> AuthMaterial {
    AuthMaterial {
        token: resolved.token,
        org_id: resolved.org_id,
        oauth: resolved.source == TokenSource::OAuth,
    }
}

/// Resolve Go root from env, config and default, stripping protocol suffixes.
pub fn resolve_go_base(config: &Config) -> String {
    if let Ok(value) = std::env::var("OCR_GO_BASE_URL") {
        if !value.trim().is_empty() {
            return normalize_go_root(&value);
        }
    }
    config
        .provider
        .get("opencode-go")
        .and_then(|p| p.effective_base_url())
        .map(normalize_go_root)
        .unwrap_or_else(|| DEFAULT_GO_BASE_URL.to_string())
}

/// Normalize a Go root that may include a protocol suffix like `/openai/v1`.
pub fn normalize_go_root(input: &str) -> String {
    let mut base = input.trim().trim_end_matches('/').to_string();
    for suffix in ["/openai/v1", "/anthropic/v1", "/anthropic", "/google/v1beta"] {
        if let Some(stripped) = base.strip_suffix(suffix) {
            base = stripped.trim_end_matches('/').to_string();
            break;
        }
    }
    base
}

fn env_key(provider: &str) -> Option<String> {
    let vars: Vec<String> = match provider {
        "opencode-go" | "opencode" => vec!["OCR_API_KEY".into(), "OPENCODE_API_KEY".into()],
        "google" => vec![
            "OCR_GOOGLE_API_KEY".into(),
            "GEMINI_API_KEY".into(),
            "GOOGLE_GENERATIVE_AI_API_KEY".into(),
            "GOOGLE_API_KEY".into(),
        ],
        other => vec![
            format!("OCR_{}_API_KEY", other.to_uppercase().replace('-', "_")),
            format!("{}_API_KEY", other.to_uppercase().replace('-', "_")),
        ],
    };
    vars.into_iter()
        .find_map(|name| std::env::var(name).ok().filter(|v| !v.trim().is_empty()))
}

fn encode_path_segment(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn retryable_status(status: u16) -> bool {
    matches!(status, 408 | 425 | 429 | 500 | 502 | 503 | 504 | 529)
}

fn retry_delay(attempt: usize, retry_after: Option<u64>) -> Duration {
    if let Some(seconds) = retry_after {
        return Duration::from_secs(seconds.min(30));
    }
    // 400ms, 1.2s, 3.6s ...
    let millis = 400u64.saturating_mul(3u64.saturating_pow((attempt.saturating_sub(1)).min(5) as u32));
    Duration::from_millis(millis.min(10_000))
}

fn error_from_value(value: &Value) -> String {
    if let Some(error) = value.get("error") {
        if let Some(message) = error.get("message").and_then(Value::as_str) {
            return message.to_string();
        }
        if let Some(message) = error.as_str() {
            return message.to_string();
        }
        return error.to_string();
    }
    value
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| value.to_string().chars().take(400).collect())
}

trait ProtocolParser: Send {
    fn parse_data(&mut self, data: &str) -> Result<Vec<StreamEvent>, ProviderError>;
}

impl ProtocolParser for chat::ChatParser {
    fn parse_data(&mut self, data: &str) -> Result<Vec<StreamEvent>, ProviderError> {
        chat::ChatParser::parse_data(self, data)
    }
}
impl ProtocolParser for responses::ResponsesParser {
    fn parse_data(&mut self, data: &str) -> Result<Vec<StreamEvent>, ProviderError> {
        responses::ResponsesParser::parse_data(self, data)
    }
}
impl ProtocolParser for messages::MessagesParser {
    fn parse_data(&mut self, data: &str) -> Result<Vec<StreamEvent>, ProviderError> {
        messages::MessagesParser::parse_data(self, data)
    }
}
impl ProtocolParser for gemini::GeminiParser {
    fn parse_data(&mut self, data: &str) -> Result<Vec<StreamEvent>, ProviderError> {
        gemini::GeminiParser::parse_data(self, data)
    }
}

struct StreamState {
    bytes: BoxStream<'static, reqwest::Result<bytes::Bytes>>,
    decoder: SseDecoder,
    parser: Box<dyn ProtocolParser + Send>,
    queue: VecDeque<Result<StreamEvent, ProviderError>>,
    done: bool,
}

fn make_stream(
    bytes: BoxStream<'static, reqwest::Result<bytes::Bytes>>,
    parser: Box<dyn ProtocolParser + Send>,
) -> ProviderStream {
    let state = StreamState {
        bytes,
        decoder: SseDecoder::new(),
        parser,
        queue: VecDeque::new(),
        done: false,
    };
    Box::pin(stream::unfold(state, |mut state| async move {
        loop {
            if let Some(item) = state.queue.pop_front() {
                return Some((item, state));
            }
            if state.done {
                return None;
            }
            match state.bytes.next().await {
                Some(Ok(chunk)) => {
                    let events = state.decoder.feed(&chunk);
                    for event in events {
                        match state.parser.parse_data(&event.data) {
                            Ok(items) => state.queue.extend(items.into_iter().map(Ok)),
                            Err(error) => {
                                state.done = true;
                                return Some((Err(error), state));
                            }
                        }
                    }
                }
                Some(Err(error)) => {
                    state.done = true;
                    return Some((Err(ProviderError::Http(error)), state));
                }
                None => {
                    state.done = true;
                    let events = state.decoder.finish();
                    for event in events {
                        match state.parser.parse_data(&event.data) {
                            Ok(items) => state.queue.extend(items.into_iter().map(Ok)),
                            Err(error) => state.queue.push_back(Err(error)),
                        }
                    }
                }
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_root_normalization_strips_protocol_suffixes() {
        assert_eq!(
            normalize_go_root("https://opencode.ai/inference/go/openai/v1/"),
            "https://opencode.ai/inference/go"
        );
        assert_eq!(
            normalize_go_root("https://opencode.ai/inference/go/anthropic"),
            "https://opencode.ai/inference/go"
        );
        assert_eq!(
            normalize_go_root("http://127.0.0.1:9999/"),
            "http://127.0.0.1:9999"
        );
    }

    #[test]
    fn gemini_path_segment_encodes_slashes() {
        assert_eq!(encode_path_segment("gemini-4-argon"), "gemini-4-argon");
        assert_eq!(encode_path_segment("models/x y"), "models%2Fx%20y");
    }
}
