//! Verifies that the agent retries when the SSE stream terminates before
//! delivering a `response.completed` event.

use codex_core::TurnInputRequest;
use codex_model_provider_info::ModelProviderInfo;
use codex_model_provider_info::WireApi;
use codex_protocol::protocol::EventMsg;
use codex_protocol::user_input::UserInput;
use core_test_support::responses;
use core_test_support::skip_if_no_network;
use core_test_support::streaming_sse::StreamingSseChunk;
use core_test_support::streaming_sse::start_streaming_sse_server;
use core_test_support::test_codex::TestCodex;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use std::time::Duration;
use tokio::sync::oneshot;

fn sse_incomplete() -> String {
    responses::sse(vec![serde_json::json!({
        "type": "response.output_item.done",
    })])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retries_on_early_close() {
    skip_if_no_network!();

    let incomplete_sse = sse_incomplete();
    let completed_sse = responses::sse_completed("resp_ok");

    let (server, _) = start_streaming_sse_server(vec![
        vec![StreamingSseChunk {
            gate: None,
            body: incomplete_sse,
        }],
        vec![StreamingSseChunk {
            gate: None,
            body: completed_sse,
        }],
    ])
    .await;

    // Configure retry behavior explicitly to avoid mutating process-wide
    // environment variables.

    let model_provider = ModelProviderInfo {
        name: "openai".into(),
        base_url: Some(format!("{}/v1", server.uri())),
        model_catalog_url: None,
        usage_url: None,
        // Environment variable that should exist in the test environment.
        // ModelClient will return an error if the environment variable for the
        // provider is not set.
        env_key: Some("PATH".into()),
        env_key_instructions: None,
        experimental_bearer_token: None,
        auth: None,
        gateway_oauth: None,
        aws: None,
        wire_api: WireApi::Responses,
        query_params: None,
        http_headers: None,
        env_http_headers: None,
        // exercise retry path: first attempt yields incomplete stream, so allow 1 retry
        request_max_retries: Some(0),
        request_body_max_bytes: None,
        stream_max_retries: Some(1),
        stream_idle_timeout_ms: Some(2000),
        websocket_connect_timeout_ms: None,
        requires_openai_auth: false,
        supports_websockets: false,
        supports_standalone_web_search: false,
        capabilities: None,
        project_id: None,
        location: None,
        credential_file: None,
        include_internal_metadata: false,
    };

    let TestCodex { codex, .. } = test_codex()
        .with_config(move |config| {
            config.model_provider = model_provider;
        })
        .build_with_streaming_server(&server)
        .await
        .unwrap();

    codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "hello".into(),
            text_elements: Vec::new(),
        }]))
        .await
        .unwrap();

    // Wait until TurnComplete (should succeed after retry).
    wait_for_event(&codex, |event| matches!(event, EventMsg::TurnComplete(_))).await;

    let requests = server.requests().await;
    assert_eq!(
        requests.len(),
        2,
        "expected retry after incomplete SSE stream"
    );

    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn grok_retries_after_responses_stream_idle_timeout() {
    skip_if_no_network!();

    let (stall_tx, stall_rx) = oneshot::channel();
    let created_sse = responses::sse(vec![serde_json::json!({
        "type": "response.created",
        "response": {"id": "resp_stalled"},
    })]);
    let completed_sse = responses::sse_completed("resp_ok");
    let (server, _) = start_streaming_sse_server(vec![
        vec![
            StreamingSseChunk {
                gate: None,
                body: created_sse,
            },
            StreamingSseChunk {
                gate: Some(stall_rx),
                body: String::new(),
            },
        ],
        vec![StreamingSseChunk {
            gate: None,
            body: completed_sse,
        }],
    ])
    .await;

    let model_provider = ModelProviderInfo {
        capabilities: None,
        gateway_oauth: None,
        model_catalog_url: None,
        usage_url: None,
        project_id: None,
        location: None,
        credential_file: None,
        include_internal_metadata: false,
        name: "grok-test".into(),
        base_url: Some(format!("{}/v1", server.uri())),
        env_key: Some("PATH".into()),
        env_key_instructions: None,
        experimental_bearer_token: None,
        auth: None,
        aws: None,
        wire_api: WireApi::Responses,
        query_params: None,
        http_headers: None,
        env_http_headers: None,
        request_max_retries: Some(0),
        request_body_max_bytes: None,
        stream_max_retries: Some(5),
        stream_idle_timeout_ms: Some(50),
        websocket_connect_timeout_ms: None,
        requires_openai_auth: false,
        supports_websockets: false,
        supports_standalone_web_search: false,
    };

    let TestCodex { codex, .. } = test_codex()
        .with_model("grok-4.5")
        .with_config(move |config| {
            config.model_provider = model_provider;
        })
        .build_with_streaming_server(&server)
        .await
        .unwrap();

    codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "recover after the network returns".into(),
            text_elements: Vec::new(),
        }]))
        .await
        .expect("turn should start or steer");

    let retry_event = tokio::time::timeout(
        Duration::from_secs(5),
        wait_for_event(&codex, |event| matches!(event, EventMsg::StreamError(_))),
    )
    .await
    .expect("Grok idle timeout should emit one visible retry event");
    let EventMsg::StreamError(retry_error) = retry_event else {
        unreachable!("predicate guarantees a stream error event");
    };
    assert!(
        retry_error.message.contains("Reconnecting... 1/1"),
        "expected bounded Grok retry status, got: {}",
        retry_error.message
    );
    assert!(
        retry_error
            .additional_details
            .as_deref()
            .is_some_and(|details| details.contains("idle timeout")),
        "expected idle-timeout retry details, got: {:?}",
        retry_error.additional_details
    );

    let turn_complete = tokio::time::timeout(
        Duration::from_secs(5),
        wait_for_event(&codex, |event| matches!(event, EventMsg::TurnComplete(_))),
    )
    .await
    .expect("turn should complete after one safe Grok stream retry");
    let EventMsg::TurnComplete(turn_complete) = turn_complete else {
        unreachable!("predicate guarantees a turn complete event");
    };
    assert_eq!(turn_complete.error, None);

    let requests = server.requests().await;
    assert_eq!(requests.len(), 2, "expected exactly one Grok retry");

    drop(stall_tx);
    server.shutdown().await;
}
