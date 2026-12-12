use super::sample_tokens;
use crate::McpOAuthClientRegistration;
use crate::McpOAuthLoginContext;
use crate::oauth::ResolvedOAuthCredentialStore;
use crate::oauth::StoredOAuthTokens;
use crate::oauth::delete_oauth_tokens;
use crate::oauth::save_oauth_tokens_to_file;
use crate::oauth::scope_upgrade::LoginSession;
use crate::oauth::scope_upgrade::ScopeUpgrade;
use crate::oauth::scope_upgrade::remember;
use crate::oauth::stored_oauth_credentials;
use crate::oauth::test_support::TempCodexHome;
use anyhow::Result;
use codex_config::types::AuthKeyringBackendKind;
use codex_config::types::OAuthCredentialsStoreMode;
use codex_keyring_store::tests::MockKeyringStore;
use oauth2::AccessToken;
use oauth2::Scope;
use oauth2::TokenResponse;
use pretty_assertions::assert_eq;

const FILE: OAuthCredentialsStoreMode = OAuthCredentialsStoreMode::File;
const BACKEND: AuthKeyringBackendKind = AuthKeyringBackendKind::Direct;
const CONTEXT: McpOAuthLoginContext = McpOAuthLoginContext {
    connection_id: 7,
    explicit_scopes: true,
};

fn session(tokens: &StoredOAuthTokens) -> LoginSession {
    LoginSession::new(
        CONTEXT,
        None,
        McpOAuthClientRegistration::Auto,
        Some(&tokens.client_id),
    )
    .unwrap()
}

async fn step_up(tokens: &StoredOAuthTokens, requested: &[&str]) -> Result<Option<ScopeUpgrade>> {
    session(tokens)
        .for_login(
            &tokens.server_name,
            &tokens.url,
            &requested
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            FILE,
            BACKEND,
        )
        .await
}

#[tokio::test]
async fn only_a_matching_challenge_accumulates_granted_scopes_once() -> Result<()> {
    let _home = TempCodexHome::new();
    let tokens = sample_tokens();
    session(&tokens).register(&tokens);
    save_oauth_tokens_to_file(&tokens)?;
    let requested = ["scope-c", "scope-b"];
    assert!(step_up(&tokens, &requested).await?.is_none());
    remember(CONTEXT.connection_id, &tokens, "access-token", "scope-a");
    assert!(step_up(&tokens, &["scope-a"]).await?.is_none());
    remember(
        CONTEXT.connection_id,
        &tokens,
        "access-token",
        "scope-b scope-c",
    );
    assert!(step_up(&tokens, &[]).await?.is_none());
    assert!(step_up(&tokens, &["scope-b"]).await?.is_none());
    let mut other = tokens.clone();
    other.server_name.push_str("-other");
    assert!(step_up(&other, &requested).await?.is_none());
    let upgrade = step_up(&tokens, &requested)
        .await?
        .expect("challenge should match");
    assert_eq!(
        ScopeUpgrade::scopes(Some(&upgrade), tokens.bound_issuer(), &requested),
        ["scope-a", "scope-b", "scope-c"]
    );
    for issuer in [None, Some("https://other.example.test")] {
        assert_eq!(
            ScopeUpgrade::scopes(Some(&upgrade), issuer, &requested),
            requested
        );
    }
    assert!(step_up(&tokens, &requested).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn scope_upgrade_does_not_cross_credentials_or_trust_invalid_scopes() -> Result<()> {
    let _home = TempCodexHome::new();
    let tokens = sample_tokens();
    session(&tokens).register(&tokens);
    save_oauth_tokens_to_file(&tokens)?;
    remember(CONTEXT.connection_id, &tokens, "stale-token", "write");
    assert!(step_up(&tokens, &["write"]).await?.is_none());
    let mut unbound = tokens.clone();
    unbound.issuer = None;
    remember(CONTEXT.connection_id, &unbound, "access-token", "write");
    assert!(step_up(&tokens, &["write"]).await?.is_none());
    remember(CONTEXT.connection_id, &tokens, "access-token", "write");
    let mut renamed = tokens.clone();
    renamed.client_id.push_str("-new");
    assert!(step_up(&renamed, &["write"]).await?.is_none());
    remember(CONTEXT.connection_id, &tokens, "access-token", "write");
    let mut replaced = tokens.clone();
    replaced
        .token_response
        .0
        .set_access_token(AccessToken::new("different-token".into()));
    save_oauth_tokens_to_file(&replaced)?;
    assert!(step_up(&tokens, &["write"]).await?.is_none());
    session(&replaced).register(&replaced);
    remember(CONTEXT.connection_id, &replaced, "different-token", "write");
    save_oauth_tokens_to_file(&tokens)?;
    assert!(step_up(&tokens, &["write"]).await?.is_some());
    save_oauth_tokens_to_file(&replaced)?;
    assert!(step_up(&replaced, &["write"]).await?.is_some());
    let mut invalid = tokens.clone();
    invalid
        .token_response
        .0
        .set_scopes(Some(vec![Scope::new("embedded space".into())]));
    save_oauth_tokens_to_file(&invalid)?;
    remember(CONTEXT.connection_id, &invalid, "access-token", "write");
    assert!(step_up(&invalid, &["write"]).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn login_context_cannot_cross_resources_or_connections() -> Result<()> {
    let _home = TempCodexHome::new();
    let tokens = sample_tokens();
    save_oauth_tokens_to_file(&tokens)?;
    session(&tokens).register(&tokens);
    remember(CONTEXT.connection_id, &tokens, "access-token", "write");
    assert!(
        LoginSession::new(
            CONTEXT,
            Some("https://other.example.test"),
            McpOAuthClientRegistration::Auto,
            None
        )
        .is_none()
    );
    assert!(LoginSession::new(CONTEXT, None, McpOAuthClientRegistration::Dcr, None).is_none());
    remember(42, &tokens, "access-token", "other");
    assert!(step_up(&tokens, &["other"]).await?.is_none());
    remember(CONTEXT.connection_id, &tokens, "access-token", "upload");
    assert!(step_up(&tokens, &["upload"]).await?.is_some());
    let other = McpOAuthLoginContext {
        connection_id: 42,
        ..CONTEXT
    };
    for session in [
        LoginSession::new(
            other,
            None,
            McpOAuthClientRegistration::Auto,
            Some(&tokens.client_id),
        ),
        LoginSession::new(CONTEXT, None, McpOAuthClientRegistration::Auto, None),
    ] {
        assert!(
            session
                .unwrap()
                .for_login(
                    &tokens.server_name,
                    &tokens.url,
                    &["write".to_owned()],
                    FILE,
                    BACKEND
                )
                .await?
                .is_none()
        );
    }
    assert!(step_up(&tokens, &["write"]).await?.is_some());
    Ok(())
}

#[tokio::test]
async fn committed_refresh_keeps_the_login_but_requires_a_new_challenge() -> Result<()> {
    let _home = TempCodexHome::new();
    let initial = sample_tokens();
    save_oauth_tokens_to_file(&initial)?;
    session(&initial).register(&initial);
    remember(CONTEXT.connection_id, &initial, "access-token", "write");
    let mut refreshed = initial.clone();
    refreshed
        .token_response
        .0
        .set_access_token(AccessToken::new("fresh".into()));
    refreshed
        .token_response
        .0
        .set_scopes(Some(vec![Scope::new("read".into())]));
    ResolvedOAuthCredentialStore::file().save_with_refresh_telemetry(
        &MockKeyringStore::default(),
        &initial.server_name,
        Some(&initial),
        &refreshed,
    )?;
    assert!(step_up(&refreshed, &["write"]).await?.is_none());
    remember(CONTEXT.connection_id, &refreshed, "fresh", "write");
    let upgrade = step_up(&refreshed, &["write"])
        .await?
        .expect("new challenge");
    assert_eq!(
        ScopeUpgrade::scopes(Some(&upgrade), refreshed.bound_issuer(), &["write"]),
        ["read", "write"]
    );
    Ok(())
}

#[tokio::test]
async fn late_upgrade_callback_cannot_restore_logged_out_or_replaced_tokens() -> Result<()> {
    let _home = TempCodexHome::new();
    let tokens = sample_tokens();
    let mut replacement = tokens.clone();
    replacement
        .token_response
        .0
        .set_access_token(AccessToken::new("replacement".into()));
    for logout in [false, true] {
        save_oauth_tokens_to_file(&tokens)?;
        session(&tokens).register(&tokens);
        remember(CONTEXT.connection_id, &tokens, "access-token", "write");
        let upgrade = step_up(&tokens, &["write"]).await?.expect("upgrade");
        if logout {
            delete_oauth_tokens(&tokens.server_name, &tokens.url, FILE, BACKEND).await?;
        } else {
            save_oauth_tokens_to_file(&replacement)?;
        }
        assert!(upgrade.save(&tokens, FILE, BACKEND).await.is_err());
        let current = stored_oauth_credentials(&tokens.server_name, &tokens.url, FILE, BACKEND)?;
        assert_eq!(
            current.map(|t| t.token_response.0.access_token().secret().clone()),
            (!logout).then(|| "replacement".to_string())
        );
    }
    Ok(())
}
