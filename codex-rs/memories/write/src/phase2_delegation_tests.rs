//! 走真实整理线程和回环请求，覆盖父配置与模型声明分别开启委派的路径。
use super::agent;
use crate::MemoryWorkspaceLock;
use crate::runtime::MemoryStartupContext;
use codex_config::test_support::CloudConfigBundleFixture;
use codex_features::Feature;
use codex_model_provider::ProviderAuthContext;
use codex_model_provider::create_model_provider;
use codex_protocol::protocol::MultiAgentVersion;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_sse_once;
use core_test_support::responses::sse;
use core_test_support::responses::start_mock_server;
use core_test_support::test_codex::test_codex;
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;

const MODEL: &str = "mock.consolidation-agent";

#[tokio::test]
async fn consolidation_does_not_delegate_when_parent_enables_v2() -> anyhow::Result<()> {
    check_consolidation(true, MultiAgentVersion::Disabled).await
}

#[tokio::test]
async fn consolidation_does_not_delegate_when_model_requests_v3() -> anyhow::Result<()> {
    check_consolidation(false, MultiAgentVersion::V3).await
}

/// 第一种配置刻意保留 agents.enabled=false，第二种只依赖模型声明。
async fn check_consolidation(
    enable_v2: bool,
    model_version: MultiAgentVersion,
) -> anyhow::Result<()> {
    let server = start_mock_server().await;
    let test = test_codex()
        .with_home(Arc::new(TempDir::new()?))
        .with_model_info_override(MODEL, move |model| {
            model.multi_agent_version = Some(model_version);
        })
        .with_config(move |config| {
            config
                .features
                .set_enabled(Feature::MultiAgentV2, enable_v2)
                .expect("fixture V2");
            config.agents_enabled = !enable_v2;
            config.memories.consolidation_model = Some(MODEL.to_string());
        })
        .build_with_auto_env(&server)
        .await?;
    let context = MemoryStartupContext::new(
        Arc::clone(&test.thread_manager),
        test.codex
            .thread_extension_data()
            .get::<ProviderAuthContext>()
            .expect("test provider"),
        test.session_configured.thread_id,
        Arc::clone(&test.codex),
        &test.config,
        test.codex.config_snapshot().await.session_source,
    );
    let config = agent::get_config(
        &test.config,
        test.config.permissions.effective_permission_profile(),
        context.provider(),
    )
    .expect("consolidation config");
    assert_eq!(
        test.config.features.enabled(Feature::MultiAgentV2),
        enable_v2
    );
    assert_eq!(test.config.agents_enabled, !enable_v2);
    let root = config.cwd.clone();
    tokio::fs::create_dir_all(&root).await?;
    let lock = Arc::new(MemoryWorkspaceLock::try_acquire(&root)?);
    let prompt = agent::get_prompt(&root, config.memories.version);
    let response = mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("phase-two"),
            ev_assistant_message("summary", "memory consolidated"),
            ev_completed("phase-two"),
        ]),
    )
    .await;
    let worker = context
        .spawn_consolidation_agent(config, prompt, lock)
        .await?;
    let request = tokio::time::timeout(Duration::from_secs(15), response.wait_for_request(0)).await;
    let version = worker.thread.multi_agent_version();
    context.shutdown_consolidation_agent(worker).await?;
    test.codex.shutdown_and_wait().await?;
    let body = request?.body_json();
    assert_eq!(body["model"], MODEL);
    assert_eq!(version, Some(MultiAgentVersion::Disabled));
    let tools = body["tools"].as_array().expect("tools");
    assert!(!tools.is_empty());
    assert!(!body["tools"].to_string().contains("\"spawn_agent\""));
    Ok(())
}

#[tokio::test]
async fn consolidation_refuses_incompatible_managed_v2_requirement() -> anyhow::Result<()> {
    let server = start_mock_server().await;
    let test = test_codex()
        .with_home(Arc::new(TempDir::new()?))
        .with_cloud_config_bundle(
            CloudConfigBundleFixture::loader_with_enterprise_requirement(
                "[features]\nmulti_agent_v2 = true",
            ),
        )
        .build_with_auto_env(&server)
        .await?;
    let provider = create_model_provider(
        test.config.model_provider.clone(),
        Some(test.thread_manager.auth_manager()),
    );
    assert!(test.config.features.enabled(Feature::MultiAgentV2));
    let config = agent::get_config(
        &test.config,
        test.config.permissions.effective_permission_profile(),
        provider.as_ref(),
    );
    test.codex.shutdown_and_wait().await?;
    assert_eq!(config.unwrap_err(), "failed_delegation_policy");
    Ok(())
}
