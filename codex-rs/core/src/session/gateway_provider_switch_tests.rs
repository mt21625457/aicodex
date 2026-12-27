use std::sync::Arc;

use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_model_provider::ProviderAuthContext;
use codex_model_provider_info::ModelProviderInfo;
use serde_json::json;

use super::SessionSettingsUpdate;
use crate::session::tests::make_session_and_context;

#[tokio::test]
async fn provider_switch_uses_thread_credentials_only_for_gateway_oauth() {
    let (session, _) = make_session_and_context().await;
    let credentials = AuthManager::from_auth_for_testing(CodexAuth::from_api_key("test-primary"));
    session
        .services
        .thread_extension_data
        .insert(ProviderAuthContext {
            credentials: Arc::clone(&credentials),
            runtime_auth: None,
        });
    let mut current = session.state.lock().await.session_configuration.clone();
    let providers = &mut Arc::make_mut(&mut current.original_config_do_not_use).model_providers;
    providers.insert(
        "gateway".into(),
        serde_json::from_value(json!({
            "base_url": "https://gateway.example.test/v1",
            "requires_openai_auth": true,
            "gateway_oauth": {
                "authorization_url": "https://login.example.test/authorize",
                "token_url": "https://login.example.test/token",
                "client_id": "test-client",
                "credentials_store": "file",
                "openai_delivery": { "kind": "header", "name": "x-primary-token" }
            }
        }))
        .unwrap(),
    );
    providers.insert(
        "third-party".into(),
        ModelProviderInfo {
            base_url: Some("https://other.example.test/v1".into()),
            ..Default::default()
        },
    );

    for permission_profile in [None, Some(current.permission_profile())] {
        let gateway = session
            .apply_session_settings(
                &current,
                &SessionSettingsUpdate {
                    model_provider: Some("gateway".into()),
                    permission_profile,
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(gateway.provider.gateway_auth_manager().unwrap().is_some());
        assert!(Arc::ptr_eq(
            &gateway.provider.auth_manager().unwrap(),
            &credentials
        ));

        let other = session
            .apply_session_settings(
                &gateway,
                &SessionSettingsUpdate {
                    model_provider: Some("third-party".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(other.provider.gateway_auth_manager().unwrap().is_none());
        assert!(other.provider.auth_manager().is_none());
    }
}
