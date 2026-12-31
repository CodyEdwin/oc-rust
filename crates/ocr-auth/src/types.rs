//! Credential types stored on disk and resolved into request tokens.

use ocr_config::paths::{DEFAULT_CONSOLE_URL, OAUTH_CLIENT_ID};
use serde::{Deserialize, Serialize};

/// OAuth or API-key credential persisted in `auth.json`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Credential {
    /// OpenCode Console account signed in with the device flow.
    #[serde(rename = "oauth")]
    OAuth {
        /// Bearer access token for Console and inference.
        access: String,
        /// Rotating refresh token.
        refresh: String,
        /// Unix timestamp in seconds when the access token expires.
        expires_at: i64,
        /// Account, organization and server metadata.
        #[serde(default)]
        metadata: CredentialMetadata,
    },
    /// API key (Go personal/service account key or another provider key).
    ApiKey {
        /// Secret key. Never log this value.
        key: String,
        /// Optional server/organization metadata.
        #[serde(default)]
        metadata: CredentialMetadata,
    },
}

/// Non-secret metadata attached to a credential.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CredentialMetadata {
    /// Console server (canonical URL, no trailing slash).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// OAuth client id bound to the token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// Organization selected at login.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org_id: Option<String>,
    /// Organization display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org_name: Option<String>,
    /// Account email, when Console returns one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    /// Console account id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
}

impl Credential {
    /// Server to use for Console calls, defaulting to OpenCode's Console.
    pub fn server(&self) -> String {
        let server = match self {
            Self::OAuth { metadata, .. } | Self::ApiKey { metadata, .. } => metadata.server.as_deref(),
        };
        let server = server.unwrap_or(DEFAULT_CONSOLE_URL);
        // Early credentials used console.opencode.ai; it maps path-for-path to the current host.
        let server = server
            .strip_prefix("https://console.opencode.ai")
            .map(|rest| format!("https://opencode.ai/console{rest}"))
            .unwrap_or_else(|| server.to_string());
        normalize_server(&server).unwrap_or(server)
    }

    /// OAuth client id bound to this credential.
    pub fn client_id(&self) -> String {
        let client = match self {
            Self::OAuth { metadata, .. } | Self::ApiKey { metadata, .. } => metadata.client_id.as_deref(),
        };
        client
            .filter(|id| matches!(*id, "opencode-cli" | "opencode-tui" | "opencode-desktop"))
            .unwrap_or(OAUTH_CLIENT_ID)
            .to_string()
    }

    /// Organization id if the login selected a workspace.
    pub fn org_id(&self) -> Option<&str> {
        match self {
            Self::OAuth { metadata, .. } | Self::ApiKey { metadata, .. } => metadata.org_id.as_deref(),
        }
    }

    /// Metadata for either credential kind.
    pub fn metadata(&self) -> &CredentialMetadata {
        match self {
            Self::OAuth { metadata, .. } | Self::ApiKey { metadata, .. } => metadata,
        }
    }
}

/// Token ready to be placed in an `Authorization: Bearer` header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedToken {
    /// Bearer token value.
    pub token: String,
    /// Organization header value, when applicable.
    pub org_id: Option<String>,
    /// Whether the token came from OAuth or an API key.
    pub source: TokenSource,
}

/// Where a resolved token came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenSource {
    /// OAuth access token (possibly rotated during resolution).
    OAuth,
    /// API key.
    ApiKey,
    /// Environment variable override.
    Environment,
}

/// Normalize a Console server URL: trim whitespace and trailing slashes.
pub fn normalize_server(input: &str) -> Result<String, String> {
    let trimmed = input.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("server URL is empty".to_string());
    }
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        return Err("server URL must start with http:// or https://".to_string());
    }
    Ok(trimmed.to_string())
}
