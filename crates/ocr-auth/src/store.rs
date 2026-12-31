//! Persistent credential store with atomic 0600 writes.

use crate::device::{refresh_oauth, revoke_oauth, OAuthToken};
use crate::types::{normalize_server, Credential, CredentialMetadata, ResolvedToken, TokenSource};
use chrono::Utc;
use ocr_config::paths::{DEFAULT_CONSOLE_URL, OAUTH_CLIENT_ID};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Refresh this many seconds before the access token actually expires.
pub const REFRESH_SKEW_SECONDS: i64 = 90;

/// Errors from auth storage and token handling.
#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    /// Local file I/O failed.
    #[error("auth storage error at {path}: {source}")]
    Storage {
        /// File involved.
        path: PathBuf,
        /// Underlying I/O failure.
        source: std::io::Error,
    },
    /// Server could not be reached or returned invalid HTTP.
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    /// Server returned a structured error.
    #[error("authentication failed ({status}): {message}")]
    Api {
        /// HTTP status.
        status: u16,
        /// Human-readable server message.
        message: String,
    },
    /// Response body did not match the expected shape.
    #[error("unexpected authentication response: {0}")]
    InvalidResponse(String),
    /// Refresh token or Console session was revoked/expired; user must log in again.
    #[error("OpenCode Console session expired or was revoked; run `ocr auth login opencode` again")]
    SignedOut,
    /// No credential is stored for an integration that requires one.
    #[error("not logged in to {0}; run `ocr auth login opencode` (or set OPENCODE_API_KEY)")]
    NotLoggedIn(String),
}

#[derive(Serialize, Deserialize)]
struct AuthFile {
    version: u32,
    credentials: BTreeMap<String, Credential>,
}

/// In-memory view of `auth.json`, saved atomically after changes.
#[derive(Clone, Debug)]
pub struct AuthStore {
    path: PathBuf,
    credentials: BTreeMap<String, Credential>,
}

impl AuthStore {
    /// Load credentials from `path`; a missing file is an empty store.
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, AuthError> {
        let path = path.into();
        let mut store = Self {
            path: path.clone(),
            credentials: BTreeMap::new(),
        };
        if path.is_file() {
            let text = fs::read_to_string(&path).map_err(|source| AuthError::Storage {
                path: path.clone(),
                source,
            })?;
            let parsed: AuthFile = serde_json::from_str(&text)
                .map_err(|e| AuthError::InvalidResponse(format!("{}: {e}", path.display())))?;
            store.credentials = parsed.credentials;
        }
        Ok(store)
    }

    /// Path of the backing file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Stored credential for an integration (for example `opencode`).
    pub fn credential(&self, integration: &str) -> Option<&Credential> {
        self.credentials.get(integration)
    }

    /// Iterate over stored integrations in stable order.
    pub fn iter(&self) -> impl Iterator<Item = (&String, &Credential)> {
        self.credentials.iter()
    }

    /// Number of stored credentials.
    pub fn len(&self) -> usize {
        self.credentials.len()
    }

    /// True when no credentials are stored.
    pub fn is_empty(&self) -> bool {
        self.credentials.is_empty()
    }

    /// Insert or replace a credential and persist immediately.
    pub fn set_credential(&mut self, integration: &str, credential: Credential) -> Result<(), AuthError> {
        self.credentials.insert(integration.to_string(), credential);
        self.save()
    }

    /// Save an API key credential.
    pub fn set_api_key(
        &mut self,
        integration: &str,
        key: &str,
        server: Option<&str>,
    ) -> Result<(), AuthError> {
        let key = key.trim();
        if key.is_empty() {
            return Err(AuthError::InvalidResponse("API key cannot be empty".into()));
        }
        let server =
            normalize_server(server.unwrap_or(DEFAULT_CONSOLE_URL)).map_err(AuthError::InvalidResponse)?;
        let credential = Credential::ApiKey {
            key: key.to_string(),
            metadata: CredentialMetadata {
                server: Some(server),
                client_id: Some(OAUTH_CLIENT_ID.to_string()),
                ..Default::default()
            },
        };
        self.set_credential(integration, credential)
    }

    /// Remove a credential and persist immediately.
    pub fn remove_credential(&mut self, integration: &str) -> Result<Option<Credential>, AuthError> {
        let removed = self.credentials.remove(integration);
        if removed.is_some() {
            self.save()?;
        }
        Ok(removed)
    }

    /// Persist the store atomically with mode 0600 on Unix.
    pub fn save(&self) -> Result<(), AuthError> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(|source| AuthError::Storage {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let document = AuthFile {
            version: 1,
            credentials: self.credentials.clone(),
        };
        let json = serde_json::to_vec_pretty(&document)
            .map_err(|e| AuthError::InvalidResponse(format!("serialize auth store: {e}")))?;
        let tmp = self
            .path
            .with_extension(format!("json.tmp-{}", std::process::id()));
        {
            let mut options = fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            options.mode(0o600);
            let mut file = options.open(&tmp).map_err(|source| AuthError::Storage {
                path: tmp.clone(),
                source,
            })?;
            file.write_all(&json).map_err(|source| AuthError::Storage {
                path: tmp.clone(),
                source,
            })?;
            file.sync_all().map_err(|source| AuthError::Storage {
                path: tmp.clone(),
                source,
            })?;
        }
        fs::rename(&tmp, &self.path).map_err(|source| AuthError::Storage {
            path: self.path.clone(),
            source,
        })?;
        #[cfg(unix)]
        {
            let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }

    /// Resolve a usable bearer token for `integration`, refreshing OAuth if needed.
    ///
    /// Environment overrides are checked by the caller/provider layer; this method
    /// only manages stored credentials.
    pub async fn resolve_token(
        &mut self,
        client: &reqwest::Client,
        integration: &str,
    ) -> Result<ResolvedToken, AuthError> {
        let credential = self
            .credentials
            .get(integration)
            .cloned()
            .ok_or_else(|| AuthError::NotLoggedIn(integration.to_string()))?;
        match credential {
            Credential::ApiKey { key, metadata } => Ok(ResolvedToken {
                token: key,
                org_id: metadata.org_id,
                source: TokenSource::ApiKey,
            }),
            Credential::OAuth {
                access,
                refresh,
                expires_at,
                mut metadata,
            } => {
                // Refresh shortly before expiry so long streaming calls do not start with a stale token.
                if Utc::now().timestamp() + REFRESH_SKEW_SECONDS < expires_at {
                    return Ok(ResolvedToken {
                        token: access,
                        org_id: metadata.org_id,
                        source: TokenSource::OAuth,
                    });
                }
                let view = Credential::OAuth {
                    access: access.clone(),
                    refresh: refresh.clone(),
                    expires_at,
                    metadata: metadata.clone(),
                };
                let server = view.server();
                let client_id = view.client_id();
                let refreshed = refresh_oauth(client, &server, &client_id, &refresh).await?;
                let updated = apply_refresh(&mut metadata, refreshed);
                self.set_credential(integration, updated.clone())?;
                let (token, org_id) = match updated {
                    Credential::OAuth { access, metadata, .. } => (access, metadata.org_id),
                    _ => unreachable!("refresh always produces OAuth credentials"),
                };
                Ok(ResolvedToken {
                    token,
                    org_id,
                    source: TokenSource::OAuth,
                })
            }
        }
    }

    /// Log out of an integration, revoking OAuth refresh tokens on a best-effort basis.
    ///
    /// Local credentials are removed even when the network revoke fails, so the
    /// user is never trapped in a half-logged-out state.
    pub async fn logout(&mut self, client: &reqwest::Client, integration: &str) -> Result<bool, AuthError> {
        let Some(credential) = self.credentials.get(integration).cloned() else {
            return Ok(false);
        };
        if let Credential::OAuth {
            refresh, metadata, ..
        } = credential
        {
            let view = Credential::OAuth {
                access: String::new(),
                refresh: refresh.clone(),
                expires_at: 0,
                metadata: metadata.clone(),
            };
            let server = view.server();
            let client_id = view.client_id();
            // Best effort only; local removal is the source of truth for this machine.
            let _ = revoke_oauth(client, &server, &client_id, &self.credentials[integration]).await;
        }
        self.remove_credential(integration)?;
        Ok(true)
    }
}

/// Turn a refresh response into an updated OAuth credential, preserving or replacing org metadata.
pub fn apply_refresh(metadata: &mut CredentialMetadata, token: OAuthToken) -> Credential {
    if let Some(org_id) = token.org_id.clone() {
        if metadata.org_id.as_deref() != Some(org_id.as_str()) {
            metadata.org_name = Some(org_id.clone());
        }
        metadata.org_id = Some(org_id);
    }
    Credential::OAuth {
        access: token.access_token,
        refresh: token.refresh_token,
        expires_at: Utc::now().timestamp() + token.expires_in,
        metadata: metadata.clone(),
    }
}

/// Default server for Console OAuth.
pub fn default_console_server() -> &'static str {
    DEFAULT_CONSOLE_URL
}
