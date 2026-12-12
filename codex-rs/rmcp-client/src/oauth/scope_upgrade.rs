//! A 403 and the subsequent interactive login belong to different MCP clients.
//! Bridge just this handoff, without storing bearer tokens or challenge headers.

use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use anyhow::Result;
use anyhow::ensure;
use codex_config::types::AuthKeyringBackendKind;
use codex_config::types::OAuthCredentialsStoreMode;
use oauth2::TokenResponse;
use sha2::Digest;
use sha2::Sha256;

use super::EnabledStoreMode;
use super::RefreshCredentialLock;
use super::StoredOAuthCredentialSnapshot;
use super::StoredOAuthTokens;
use super::save_oauth_tokens_with_lock_held;
use super::stored_oauth_credential_snapshot;
use crate::McpOAuthClientRegistration;
use crate::McpOAuthLoginContext;
use crate::www_authenticate::valid_scope_token;

const MAX_PENDING: usize = 64;
const MAX_AGE: Duration = Duration::from_secs(300);
static RECENT: Mutex<VecDeque<RecentLogin>> = Mutex::new(VecDeque::new());

struct RecentLogin {
    session: LoginSession,
    grant: [u8; 32],
    challenges: VecDeque<Challenge>,
}

struct Challenge {
    request: [u8; 32],
    received: Instant,
}

fn fingerprint<'a>(parts: impl IntoIterator<Item = &'a str>) -> [u8; 32] {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update(part.len().to_le_bytes());
        hash.update(part.as_bytes());
    }
    hash.finalize().into()
}

fn request_key(name: &str, url: &str, mut scopes: Vec<&str>) -> Option<[u8; 32]> {
    if scopes.is_empty() || !scopes.iter().all(|s| valid_scope_token(s)) {
        return None;
    }
    scopes.sort_unstable();
    scopes.dedup();
    Some(fingerprint([name, url].into_iter().chain(scopes)))
}

fn grant_key(tokens: &StoredOAuthTokens) -> Option<[u8; 32]> {
    Some(fingerprint([
        tokens.server_name.as_str(),
        tokens.url.as_str(),
        tokens.bound_issuer()?,
        tokens.client_id.as_str(),
        tokens.token_response.0.access_token().secret().as_str(),
    ]))
}

pub(super) fn remember(connection_id: u64, tokens: &StoredOAuthTokens, sent: &str, required: &str) {
    if sent.is_empty() || tokens.token_response.0.access_token().secret() != sent {
        return;
    }
    let Some(request) = request_key(
        &tokens.server_name,
        &tokens.url,
        required.split(' ').collect(),
    ) else {
        return;
    };
    let Some(grant) = grant_key(tokens) else {
        return;
    };
    let mut recent = RECENT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(login) = recent
        .iter_mut()
        .find(|entry| entry.grant == grant && entry.session.connection_id == connection_id)
    {
        login
            .challenges
            .retain(|c| c.request != request && c.received.elapsed() < MAX_AGE);
        if login.challenges.len() >= MAX_PENDING {
            login.challenges.pop_front();
        }
        login.challenges.push_back(Challenge {
            request,
            received: Instant::now(),
        });
    }
}

/// Only a committed refresh can continue a login with a rotated access token.
/// Challenges against the old token expire even if the new token has the same scope.
pub(super) fn refreshed(previous: &StoredOAuthTokens, current: &StoredOAuthTokens) {
    if previous.server_name != current.server_name
        || previous.url != current.url
        || previous.issuer != current.issuer
        || previous.client_id != current.client_id
    {
        return;
    }
    let (Some(old), Some(new)) = (grant_key(previous), grant_key(current)) else {
        return;
    };
    let mut recent = RECENT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(login) = recent.iter_mut().find(|entry| entry.grant == old) {
        login.grant = new;
        login.challenges.clear();
    }
}

/// Scope challenges never authorize a new registration or a different resource.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct LoginSession {
    connection_id: u64,
    configured_client: Option<[u8; 32]>,
}

impl LoginSession {
    pub(crate) fn new(
        context: McpOAuthLoginContext,
        resource: Option<&str>,
        registration: McpOAuthClientRegistration,
        configured_client: Option<&str>,
    ) -> Option<Self> {
        if resource.is_some() || registration != McpOAuthClientRegistration::Auto {
            return None;
        }
        Some(Self {
            connection_id: context.connection_id,
            configured_client: configured_client.map(|id| fingerprint([id])),
        })
    }

    pub(crate) fn register(self, tokens: &StoredOAuthTokens) {
        let Some(grant) = grant_key(tokens) else {
            return;
        };
        let mut recent = RECENT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        recent.retain(|entry| entry.grant != grant);
        if recent.len() >= MAX_PENDING {
            recent.pop_front();
        }
        recent.push_back(RecentLogin {
            session: self,
            grant,
            challenges: VecDeque::new(),
        });
    }

    pub(crate) async fn for_login(
        self,
        name: &str,
        url: &str,
        scopes: &[String],
        mode: OAuthCredentialsStoreMode,
        backend: AuthKeyringBackendKind,
    ) -> Result<Option<ScopeUpgrade>> {
        let Some(key) = request_key(name, url, scopes.iter().map(String::as_str).collect()) else {
            return Ok(None);
        };
        let matches = |entry: &RecentLogin| {
            entry.session == self
                && entry
                    .challenges
                    .iter()
                    .any(|c| c.request == key && c.received.elapsed() < MAX_AGE)
        };
        // Avoid touching the keyring for normal logins. Recheck after the read
        // so two simultaneous interactive requests cannot both consume a 403.
        if !RECENT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(matches)
        {
            return Ok(None);
        }
        let name = name.to_owned();
        let url = url.to_owned();
        let Some(snapshot) = tokio::task::spawn_blocking(move || {
            stored_oauth_credential_snapshot(&name, &url, mode, backend)
        })
        .await??
        else {
            return Ok(None);
        };
        let Some(grant) = grant_key(snapshot.credentials()) else {
            return Ok(None);
        };
        let mut recent = RECENT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(entry) = recent
            .iter_mut()
            .find(|entry| entry.grant == grant && matches(entry))
        else {
            return Ok(None);
        };
        entry.challenges.retain(|c| c.request != key);
        drop(recent);
        Ok(ScopeUpgrade::from_grant(snapshot, scopes))
    }
}

pub(crate) struct ScopeUpgrade {
    snapshot: StoredOAuthCredentialSnapshot,
    granted: Vec<String>,
}

impl ScopeUpgrade {
    pub(crate) fn matches_issuer(&self, issuer: Option<&str>) -> bool {
        self.snapshot.credentials().bound_issuer() == issuer
    }

    /// A user may log out, switch accounts, or narrow a grant while the
    /// browser is open. Serialize the final comparison with credential writes.
    pub(crate) async fn save(
        self,
        tokens: &StoredOAuthTokens,
        mode: OAuthCredentialsStoreMode,
        backend: AuthKeyringBackendKind,
    ) -> Result<()> {
        let lock =
            RefreshCredentialLock::acquire_for_server(&tokens.server_name, &tokens.url).await?;
        let tokens = tokens.clone();
        tokio::task::spawn_blocking(move || {
            let current =
                stored_oauth_credential_snapshot(&tokens.server_name, &tokens.url, mode, backend)?;
            ensure!(
                current.as_ref() == Some(&self.snapshot),
                "MCP OAuth credentials changed during scope upgrade. Please sign in again."
            );
            save_oauth_tokens_with_lock_held(
                &lock,
                &tokens.server_name,
                &tokens,
                EnabledStoreMode::require(mode)?,
                backend,
            )
        })
        .await?
    }

    /// Bind the previous grant to the issuer actually selected by discovery.
    pub(crate) fn scopes<'a>(
        upgrade: Option<&'a Self>,
        issuer: Option<&str>,
        requested: &'a [&'a str],
    ) -> Vec<&'a str> {
        let Some(upgrade) = upgrade.filter(|u| u.matches_issuer(issuer)) else {
            return requested.to_vec();
        };
        let mut seen = HashSet::new();
        upgrade
            .granted
            .iter()
            .map(String::as_str)
            .chain(requested.iter().copied())
            .filter(|scope| seen.insert(*scope))
            .collect()
    }

    fn from_grant(snapshot: StoredOAuthCredentialSnapshot, scopes: &[String]) -> Option<Self> {
        let tokens = snapshot.credentials();
        let granted = tokens.token_response.0.scopes()?;
        if !granted.iter().all(|scope| valid_scope_token(scope))
            || scopes
                .iter()
                .all(|s| granted.iter().any(|prior| prior.as_str() == s))
        {
            return None;
        }
        Some(Self {
            granted: granted.iter().map(|scope| scope.to_string()).collect(),
            snapshot,
        })
    }
}
