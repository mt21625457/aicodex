//! 从真实 error 通知取回等待身份，再经 JSON-RPC 唤醒，不构造第二轮输入。

use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use app_test_support::MockResponsesConfig;
use app_test_support::TestAppServer;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::ErrorNotification;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::TurnCompletedNotification;
use codex_app_server_protocol::TurnInterruptParams;
use codex_app_server_protocol::TurnInterruptResponse;
use codex_app_server_protocol::TurnRetryNowParams;
use codex_app_server_protocol::TurnRetryNowResponse;
use codex_app_server_protocol::TurnRetryNowStatus;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::TurnStartResponse;
use codex_app_server_protocol::TurnStatus;
use codex_app_server_protocol::UserInput;
use core_test_support::responses;
use pretty_assertions::assert_eq;
use serde_json::json;
use tempfile::TempDir;
use tokio::net::TcpSocket;
use tokio::time::timeout;
use wiremock::ResponseTemplate;

async fn start_wait(
    home: &TempDir,
    uri: &str,
    expected_reason: &str,
) -> Result<(TestAppServer, TurnRetryNowParams)> {
    MockResponsesConfig::new(uri)
        .with_provider_config("supports_websockets = false")
        .write(home.path())?;
    let path = home.path().join("config.toml");
    let config =
        std::fs::read_to_string(&path)?.replace("stream_max_retries = 0", "stream_max_retries = 2");
    std::fs::write(path, config)?;
    let mut app = TestAppServer::builder()
        .with_codex_home(home.path())
        .build_initialized()
        .await?;
    let thread = app.start_thread(ThreadStartParams::default()).await?.thread;
    let started: TurnStartResponse = app
        .request(|request_id| ClientRequest::TurnStart {
            request_id,
            params: TurnStartParams {
                thread_id: thread.id.clone(),
                input: vec![UserInput::Text {
                    text: "retry test".into(),
                    text_elements: Vec::new(),
                }],
                ..Default::default()
            },
        })
        .await?;
    let error: ErrorNotification =
        timeout(Duration::from_secs(15), app.read_notification("error")).await??;
    assert!(error.will_retry);
    assert_eq!(error.thread_id, thread.id);
    assert_eq!(error.turn_id, started.turn.id);
    let recovery = error.recovery.context("missing recovery plan")?;
    assert_eq!(recovery.reason, expected_reason);
    assert_eq!(recovery.can_retry_now, Some(true));
    let target = TurnRetryNowParams {
        thread_id: error.thread_id,
        turn_id: error.turn_id,
        request_id: recovery.request_id,
        attempt: recovery.attempt,
    };
    Ok((app, target))
}

async fn retry(app: &mut TestAppServer, params: &TurnRetryNowParams) -> Result<TurnRetryNowStatus> {
    let reply: TurnRetryNowResponse = app
        .request(|request_id| ClientRequest::TurnRetryNow {
            request_id,
            params: params.clone(),
        })
        .await?;
    Ok(reply.status)
}

async fn stop(app: &mut TestAppServer, params: &TurnRetryNowParams) -> Result<()> {
    let _: TurnInterruptResponse = app
        .request(|request_id| ClientRequest::TurnInterrupt {
            request_id,
            params: TurnInterruptParams {
                thread_id: params.thread_id.clone(),
                turn_id: params.turn_id.clone(),
            },
        })
        .await?;
    Ok(())
}

#[tokio::test]
async fn connection_retry_wakes_once_and_original_turn_remains_interruptible() -> Result<()> {
    // 占用但不监听本地端口，触发有界的连接等待，避免以固定 sleep 猜测是否已登记。
    let socket = TcpSocket::new_v4()?;
    socket.bind("127.0.0.1:0".parse()?)?;
    let home = TempDir::new()?;
    let uri = format!("http://{}", socket.local_addr()?);
    let (mut app, target) = start_wait(&home, &uri, "connection").await?;
    let mut wrong = target.clone();
    wrong.attempt += 1;
    assert_eq!(retry(&mut app, &wrong).await?, TurnRetryNowStatus::Stale);
    assert_eq!(
        retry(&mut app, &target).await?,
        TurnRetryNowStatus::Accepted
    );
    assert_eq!(retry(&mut app, &target).await?, TurnRetryNowStatus::Stale);
    stop(&mut app, &target).await?;
    assert_eq!(retry(&mut app, &target).await?, TurnRetryNowStatus::Stale);
    Ok(())
}

#[tokio::test]
async fn manual_capacity_retry_skips_server_delay_and_finishes_the_original_turn() -> Result<()> {
    let server = responses::start_mock_server().await;
    let requests = responses::mount_response_once(
        &server,
        ResponseTemplate::new(503)
            .insert_header("Retry-After", "300")
            .set_body_json(json!({"error": {"code": "server_is_overloaded"}})),
    )
    .await;
    let resumed = responses::mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_assistant_message("message", "recovered"),
            responses::ev_completed("completed"),
        ]),
    )
    .await;
    let home = TempDir::new()?;
    let (mut app, target) = start_wait(&home, &server.uri(), "capacity").await?;
    assert!(resumed.requests().is_empty());
    assert_eq!(
        retry(&mut app, &target).await?,
        TurnRetryNowStatus::Accepted
    );
    let completed: TurnCompletedNotification = timeout(
        Duration::from_secs(15),
        app.read_notification("turn/completed"),
    )
    .await??;
    assert_eq!(completed.turn.id, target.turn_id);
    assert_eq!(completed.turn.status, TurnStatus::Completed);
    assert_eq!(retry(&mut app, &target).await?, TurnRetryNowStatus::Stale);
    assert_eq!(requests.requests().len(), 1);
    assert_eq!(resumed.requests().len(), 1);
    Ok(())
}
