//! 用实际的 HTTP 请求检查同一个取证任务跨批次、跨模型和跨供应商的隔离。

use super::HousekeeperSampler;
use super::SampleOutcome;
use crate::sampling::context_input;
use anyhow::Context;
use codex_protocol::config_types::SERVICE_TIER_DEFAULT_REQUEST_VALUE;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::openai_models::ReasoningEffortPreset;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::protocol::TruncationPolicy;
use codex_protocol::turn_input::TurnInputRequest;
use codex_protocol::user_input::UserInput;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_reasoning_item;
use core_test_support::responses::mount_response_handler;
use core_test_support::responses::mount_sse_once;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::sse;
use core_test_support::responses::sse_response;
use core_test_support::responses::start_mock_server;
use core_test_support::test_codex::test_codex;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::time::Duration;

fn routing_reply() -> String {
    sse(vec![
        ev_reasoning_item("rs_private", &[], &["private reasoning"]),
        ev_assistant_message("msg_routing", r#"{"routes":[],"descriptions":[]}"#),
        ev_completed("routing"),
    ])
}

async fn route(sampler: &mut HousekeeperSampler, text: &str) -> anyhow::Result<()> {
    sampler.refresh_model().await?;
    let (_, outcome) = sampler
        .sample(1, |_| {
            context_input(
                "guardian_housekeeper_input",
                &json!({"source_count":1,"catalog":{},"sources":[{"text":text}]}),
                TruncationPolicy::Tokens(1024),
            )
        })
        .await?;
    let SampleOutcome::Reply(_, batch) = outcome else {
        anyhow::bail!("expected a routing reply")
    };
    sampler.commit(batch);
    Ok(())
}

#[tokio::test]
async fn deepseek_housekeeper_follows_model_and_provider_without_replaying_private_context()
-> anyhow::Result<()> {
    core_test_support::skip_if_no_network!(Ok(()));
    let first = start_mock_server().await;
    let second = start_mock_server().await;
    let alternate_url = format!("{}/v1", second.uri());
    let test = test_codex()
        .with_model_info_override("deepseek-v4-pro", |model| {
            model.context_window = Some(16_384);
            model.effective_context_window_percent = 100;
            model.auto_review_model_override = Some("codex-auto-review".to_owned());
            model.default_reasoning_level = Some(ReasoningEffort::Persistent);
            model.supported_reasoning_levels = vec![ReasoningEffortPreset {
                effort: ReasoningEffort::Persistent,
                description: String::new(),
            }];
        })
        .with_config(move |config| {
            config.model_provider.supports_websockets = true;
            let mut alternate = config.model_provider.clone();
            alternate.base_url = Some(alternate_url);
            config.model_providers.insert("alternate".into(), alternate);
        })
        .build_with_auto_env(&first)
        .await?;
    let mut sampler = HousekeeperSampler::new(
        &test.codex,
        &test.thread_manager,
        None,
        /*follow_active_model*/ true,
    )
    .await?;
    assert_eq!(sampler.input_limit, 16_384);
    let calls = mount_sse_sequence(&first, vec![routing_reply(); 3]).await;
    let alternate = mount_sse_once(&second, routing_reply()).await;
    route(&mut sampler, "first source").await?;
    route(&mut sampler, "second source").await?;
    let requests = calls.requests();
    assert_eq!(requests.len(), 2);
    let a = requests[0].body_json();
    let b = requests[1].body_json();
    assert_eq!(a["model"], "deepseek-v4-pro");
    assert_eq!(a["reasoning"]["effort"], "disabled");
    assert_eq!(b["model"], a["model"]);
    assert_eq!(a["prompt_cache_key"], b["prompt_cache_key"]);
    assert!(b["input"].to_string().contains("first source"));
    assert!(b["input"].to_string().contains("private reasoning"));
    assert!(
        b["input"]
            .as_array()
            .context("input")?
            .iter()
            .all(|item| item.get("id").is_none())
    );
    test.codex
        .update_thread_settings(ThreadSettingsOverrides {
            model: Some("gpt-5.5".into()),
            ..Default::default()
        })
        .await?;
    route(&mut sampler, "third source").await?;
    let c = calls.requests()[2].body_json();
    assert_eq!(c["model"], "gpt-5.5");
    // 同一服务还接收内核启动预热和其他扩展握手，只匹配本次取证的窗口。
    // 同一网关的 GPT 窗口应尝试升级，DeepSeek 的两批均须直接走 HTTP。
    let log = first
        .received_requests()
        .await
        .context("missing request log")?;
    let upgraded = |body: &serde_json::Value| {
        let window = body["client_metadata"]["x-codex-window-id"].as_str();
        log.iter().any(|request| {
            request.method == http::Method::GET
                && request.url.path().ends_with("/responses")
                && request
                    .headers
                    .get("x-openai-subagent")
                    .is_some_and(|value| value == "guardian")
                && request
                    .headers
                    .get("x-codex-window-id")
                    .is_some_and(|value| window.is_some_and(|window| value == window))
        })
    };
    assert!(!upgraded(&a));
    assert!(!upgraded(&b));
    assert!(upgraded(&c));
    assert_ne!(b["prompt_cache_key"], c["prompt_cache_key"]);
    assert_ne!(
        b["client_metadata"]["thread_id"],
        c["client_metadata"]["thread_id"]
    );
    assert!(!c["input"].to_string().contains("private reasoning"));
    assert!(!c["input"].to_string().contains("second source"));
    assert!(c["input"].to_string().contains("third source"));
    // 同名模型切换供应商也必须重建连接和会话，旧请求不可重放到新地址。
    test.codex
        .update_thread_settings(ThreadSettingsOverrides {
            model_provider: Some("alternate".into()),
            ..Default::default()
        })
        .await?;
    route(&mut sampler, "fourth source").await?;
    let d = alternate.single_request().body_json();
    assert_eq!(calls.requests().len(), 3);
    assert_eq!(d["model"], "gpt-5.5");
    assert_ne!(c["prompt_cache_key"], d["prompt_cache_key"]);
    assert!(!d["input"].to_string().contains("third source"));
    assert!(d["input"].to_string().contains("fourth source"));
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test]
async fn active_deepseek_turn_keeps_its_route_when_future_defaults_change() -> anyhow::Result<()> {
    core_test_support::skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let future = start_mock_server().await;
    let future_url = format!("{}/v1", future.uri());
    let test = test_codex()
        .with_model_info_override("deepseek-v4-pro", |_| {})
        .with_config(move |config| {
            config.service_tier = Some("flex".into());
            let mut alternate = config.model_provider.clone();
            alternate.base_url = Some(future_url);
            config.model_providers.insert("future".into(), alternate);
        })
        .build_with_auto_env(&server)
        .await?;
    // 挂起主请求，收到真实请求后才修改未来回合设置，避免靠计时猜测当前状态。
    let calls = mount_response_handler(&server, |request| {
        if request.header("x-openai-subagent").as_deref() == Some("guardian") {
            sse_response(routing_reply())
        } else {
            sse_response(sse(vec![ev_completed("main")])).set_delay(Duration::from_secs(60))
        }
    })
    .await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "main request".into(),
            text_elements: vec![],
        }]))
        .await?;
    tokio::time::timeout(Duration::from_secs(15), calls.wait_for_request(0)).await?;
    assert_eq!(calls.requests()[0].body_json()["service_tier"], "flex");
    test.codex
        .update_thread_settings(ThreadSettingsOverrides {
            service_tier: Some(None),
            ..Default::default()
        })
        .await?;
    assert_eq!(
        test.codex
            .configured_snapshot()
            .await
            .service_tier
            .as_deref(),
        Some(SERVICE_TIER_DEFAULT_REQUEST_VALUE)
    );
    let mut sampler = HousekeeperSampler::new(
        &test.codex,
        &test.thread_manager,
        None,
        /*follow_active_model*/ true,
    )
    .await?;
    route(&mut sampler, "first live source").await?;
    assert_eq!(calls.requests()[1].body_json()["service_tier"], "flex");

    test.codex
        .update_thread_settings(ThreadSettingsOverrides {
            model: Some("gpt-5.5".into()),
            model_provider: Some("future".into()),
            ..Default::default()
        })
        .await?;
    assert_eq!(
        test.codex.config_snapshot().await.model_provider_id,
        "future"
    );
    route(&mut sampler, "second live source").await?;
    let requests = calls.requests();
    assert_eq!(requests.len(), 3);
    let body = requests[2].body_json();
    assert_eq!(body["model"], "deepseek-v4-pro");
    assert_eq!(body["service_tier"], "flex");
    assert!(
        core_test_support::responses::received_responses_requests(&future)
            .await
            .is_empty()
    );
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test]
async fn unmarked_housekeeper_keeps_legacy_model_for_deepseek() -> anyhow::Result<()> {
    core_test_support::skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let test = test_codex()
        .with_model("deepseek-v4-pro")
        .build_with_auto_env(&server)
        .await?;
    let mut sampler = HousekeeperSampler::new(
        &test.codex,
        &test.thread_manager,
        None,
        /*follow_active_model*/ false,
    )
    .await?;
    let reply = mount_sse_once(&server, routing_reply()).await;
    route(&mut sampler, "source").await?;
    assert_eq!(reply.single_request().body_json()["model"], "gpt-5.6-luna");
    test.codex.shutdown_and_wait().await?;
    Ok(())
}
