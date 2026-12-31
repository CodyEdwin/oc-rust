//! Authentication for `ocr`: OpenCode Console device OAuth, token refresh and
//! revocation, API keys, and the persistent credential store.
//!
//! Cody Reichenbach's OpenCode Go subscription signs in through the real Console
//! device flow; the resulting bearer token is used for Go inference (`/v1/usage`,
//! `/openai/v1/...`, `/anthropic/v1/...`, `/google/v1beta/...`).

pub mod device;
pub mod store;
pub mod types;

pub use device::{
    fetch_go_usage, refresh_oauth, revoke_oauth, start_device_login, wait_for_device_login, DeviceCode,
    DeviceLogin, OAuthToken,
};
pub use store::{AuthError, AuthStore, REFRESH_SKEW_SECONDS};
pub use types::{normalize_server, Credential, CredentialMetadata, ResolvedToken, TokenSource};

/// User agent sent to Console and inference APIs for attribution.
pub fn user_agent() -> String {
    format!("ocr/{} (Cody Reichenbach)", env!("CARGO_PKG_VERSION"))
}

/// Shared HTTP client configuration used by auth and provider code.
///
/// The client has no overall request timeout (streaming responses can last
/// minutes) but bounds connection establishment so offline errors are fast.
pub fn build_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(user_agent())
        .connect_timeout(std::time::Duration::from_secs(15))
        .pool_idle_timeout(std::time::Duration::from_secs(60))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}
