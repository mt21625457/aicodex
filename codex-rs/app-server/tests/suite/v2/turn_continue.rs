//! 直接驱动 app-server 进程并检查发送给模型的原始请求，防止只隐藏界面上的续做消息。
use anyhow::Context;
use anyhow::Result;
use app_test_support::MockResponsesConfig;
use app_test_support::TestAppServer;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ThreadHistoryMode;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::ThreadReadParams;
use codex_app_server_protocol::ThreadReadResponse;
use codex_app_server_protocol::ThreadResumeParams;
use codex_app_server_protocol::ThreadResumeResponse;
use codex_app_server_protocol::ThreadRevertParams;
use codex_app_server_protocol::ThreadRevertResponse;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::ThreadStartResponse;
use codex_app_server_protocol::ThreadTurnsListParams;
use codex_app_server_protocol::ThreadTurnsListResponse;
use codex_app_server_protocol::TurnCompletedNotification;
use codex_app_server_protocol::TurnContinueParams;
use codex_app_server_protocol::TurnContinueResponse;
use codex_app_server_protocol::TurnInterruptParams;
use codex_app_server_protocol::TurnInterruptResponse;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::TurnStartResponse;
use codex_app_server_protocol::TurnStartedNotification;
use codex_app_server_protocol::TurnStatus;
use codex_app_server_protocol::UserInput;
use codex_protocol::config_types::CollaborationMode;
use codex_protocol::config_types::ModeKind;
use codex_protocol::config_types::Settings;
use core_test_support::responses;
use core_test_support::streaming_sse::StreamingSseChunk;
use core_test_support::streaming_sse::StreamingSseServer;
use core_test_support::streaming_sse::start_streaming_sse_server;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::time::Duration;
use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::time::timeout;

const TIMEOUT: Duration = Duration::from_secs(10);
const ORIGINAL: &str = "Inspect the synthetic fixture.";

/// 普通模式先执行一个无外部副作用的工具。Plan 模式不能使用 update_plan。
/// 第二段 SSE 在助手消息已送达后保持打开，由客户端真实中断，不靠定时休眠制造竞态。
async fn gated_provider(mode: ModeKind) -> (StreamingSseServer, oneshot::Sender<()>) {
    let (hold, gate) = oneshot::channel();
    let mut streams = Vec::new();
    if mode == ModeKind::Default {
        streams.push(vec![StreamingSseChunk {
            gate: None,
            body: responses::sse(vec![
                responses::ev_response_created("resp-tool"),
                responses::ev_function_call(
                    "saved-plan",
                    "update_plan",
                    r#"{"plan":[{"step":"inspect","status":"in_progress"}]}"#,
                ),
                responses::ev_completed("resp-tool"),
            ]),
        }]);
    }
    streams.push(vec![
        StreamingSseChunk {
            gate: None,
            body: responses::sse(vec![
                responses::ev_response_created("resp-partial"),
                responses::ev_assistant_message("msg-before", "Before the stop."),
            ]),
        },
        StreamingSseChunk {
            gate: Some(gate),
            body: responses::sse(vec![responses::ev_completed("resp-partial")]),
        },
    ]);
    streams.push(vec![StreamingSseChunk {
        gate: None,
        body: responses::sse(vec![
            responses::ev_response_created("resp-finish"),
            responses::ev_assistant_message("msg-after", "After the stop."),
            responses::ev_completed("resp-finish"),
        ]),
    }]);
    let (provider, _completions) = start_streaming_sse_server(streams).await;
    (provider, hold)
}

async fn assert_rejected(
    app: &mut TestAppServer,
    thread: &str,
    previous: &str,
    reason: &str,
) -> Result<()> {
    let id = app
        .send_raw_request(
            "turn/continue",
            Some(json!({
                "threadId": thread,
                "expectedPreviousTurnId": previous,
            })),
        )
        .await?;
    let rejected = timeout(
        TIMEOUT,
        app.read_stream_until_error_message(RequestId::Integer(id)),
    )
    .await??;
    assert_eq!(rejected.error.code, -32600);
    assert_eq!(
        rejected.error.data.context("structured rejection")?["reason"],
        reason
    );
    Ok(())
}

async fn interrupt_after_message(
    app: &mut TestAppServer,
    thread: &str,
    mode: ModeKind,
    scenario: Scenario,
) -> Result<String> {
    let TurnStartResponse { turn } = app
        .request(|request_id| ClientRequest::TurnStart {
            request_id,
            params: TurnStartParams {
                thread_id: thread.into(),
                input: vec![UserInput::Text {
                    text: ORIGINAL.into(),
                    text_elements: vec![],
                }],
                collaboration_mode: Some(CollaborationMode {
                    mode,
                    settings: Settings {
                        model: "mock-model".into(),
                        reasoning_effort: None,
                        developer_instructions: None,
                    },
                }),
                ..Default::default()
            },
        })
        .await?;
    let started: TurnStartedNotification =
        timeout(TIMEOUT, app.read_notification("turn/started")).await??;
    assert_eq!(started.turn.id, turn.id);
    timeout(
        TIMEOUT,
        app.read_stream_until_matching_notification("first assistant message", |notification| {
            notification.method == "item/completed"
                && notification.params.as_ref().is_some_and(|params| {
                    params["turnId"] == turn.id && params["item"]["text"] == "Before the stop."
                })
        }),
    )
    .await??;
    assert_rejected(app, thread, &turn.id, "threadBusy").await?;
    let _: TurnInterruptResponse = app
        .request(|request_id| ClientRequest::TurnInterrupt {
            request_id,
            params: TurnInterruptParams {
                thread_id: thread.into(),
                turn_id: if scenario == Scenario::Untargeted {
                    String::new()
                } else {
                    turn.id.clone()
                },
            },
        })
        .await?;
    let stopped: TurnCompletedNotification =
        timeout(TIMEOUT, app.read_notification("turn/completed")).await??;
    assert_eq!(stopped.turn.id, turn.id);
    assert_eq!(stopped.turn.status, TurnStatus::Interrupted);
    Ok(turn.id)
}

/// 比较请求中的用户内容，允许保留内核的中断标记，任何续做提示词或空消息都应被发现。
fn assert_model_history(requests: &[Vec<u8>], mode: ModeKind) -> Result<()> {
    let expected = if mode == ModeKind::Default { 3 } else { 2 };
    assert_eq!(requests.len(), expected);
    let initial: Value = serde_json::from_slice(&requests[0])?;
    let continued: Value = serde_json::from_slice(&requests[expected - 1])?;
    let users = |body: &Value| -> Result<Vec<Value>> {
        Ok(body["input"]
            .as_array()
            .context("request input")?
            .iter()
            .filter(|item| item["role"] == "user")
            .filter(|item| {
                !matches!(item["content"].as_array().map(Vec::as_slice), Some([part])
                if part["text"].as_str().is_some_and(|s| {
                    s.starts_with("<turn_aborted>") && s.ends_with("</turn_aborted>")
                }))
            })
            .map(|item| item["content"].clone())
            .collect())
    };
    assert_eq!(users(&initial)?, users(&continued)?);
    let input = continued["input"].as_array().context("continued input")?;
    assert_eq!(
        input
            .iter()
            .filter(|item| item["content"][0]["text"] == ORIGINAL)
            .count(),
        1
    );
    assert!(input.iter().any(
        |item| item["role"] == "assistant" && item["content"][0]["text"] == "Before the stop."
    ));
    if mode == ModeKind::Default {
        assert!(
            input
                .iter()
                .any(|item| item["type"] == "function_call_output"
                    && item["call_id"] == "saved-plan"
                    && item["output"] == "Plan updated")
        );
    }
    Ok(())
}

/// 读取持久化记录，避免仅验证了屏幕上最终的消息投影。
async fn assert_history(
    app: &mut TestAppServer,
    thread: &str,
    old_id: &str,
    new_id: &str,
) -> Result<()> {
    let read: ThreadReadResponse = app
        .request(|request_id| ClientRequest::ThreadRead {
            request_id,
            params: ThreadReadParams {
                thread_id: thread.into(),
                include_turns: true,
                items_view: None,
            },
        })
        .await?;
    let [previous, continued] = read.thread.turns.as_slice() else {
        anyhow::bail!("expected just the original and continued turns");
    };
    assert_eq!(previous.id, old_id);
    assert_eq!(previous.status, TurnStatus::Interrupted);
    assert!(previous.item_payloads().any(|item| {
        matches!(item, ThreadItemPayload::UserMessage { content, .. } if
            matches!(content.as_slice(), [UserInput::Text { text, .. }] if text == ORIGINAL))
    }));
    assert_eq!(continued.id, new_id);
    assert_eq!(continued.status, TurnStatus::Completed);
    assert!(
        !continued
            .item_payloads()
            .any(|item| matches!(item, ThreadItemPayload::UserMessage { .. }))
    );
    assert!(continued.item_payloads().any(|item| {
        matches!(item, ThreadItemPayload::AgentMessage { text, .. } if text == "After the stop.")
    }));
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scenario {
    Live,
    Restart,
    Revert,
    Untargeted,
}

#[test_case::test_case(ModeKind::Default, Scenario::Untargeted; "startup_interrupt_does_not_grant_continuation")]
#[test_case::test_case(ModeKind::Default, Scenario::Live; "active_session_preserves_tool_output")]
#[test_case::test_case(ModeKind::Default, Scenario::Revert; "revert_does_not_reactivate_manual_stop")]
#[test_case::test_case(ModeKind::Default, Scenario::Restart; "cold_resume_preserves_tool_output")]
#[test_case::test_case(ModeKind::Plan, Scenario::Live; "plan_mode_accepts_manual_continuation")]
#[tokio::test]
async fn continue_only_latest_interrupted_turn_without_new_input(
    mode: ModeKind,
    scenario: Scenario,
) -> Result<()> {
    let (server, hold) = gated_provider(mode).await;
    let home = TempDir::new()?;
    MockResponsesConfig::new(server.uri())
        .with_root_config("tools.update_plan.enabled = true")
        .write(home.path())?;
    // 默认测试环境会为每个进程创建不同工作目录。冷恢复显式绑定原目录，
    // 避免环境切换引入新上下文，让出站内容可以严格逐项比对。
    let cwd = home.path().canonicalize()?.to_string_lossy().into_owned();
    let launch = || {
        TestAppServer::builder()
            .with_codex_home(home.path())
            .without_auto_env()
            .without_managed_config()
    };
    let mut app = launch().build_initialized().await?;
    let started: ThreadStartResponse = app
        .request(|request_id| ClientRequest::ThreadStart {
            request_id,
            params: ThreadStartParams {
                model: Some("mock-model".into()),
                cwd: Some(cwd.clone()),
                history_mode: (scenario == Scenario::Revert)
                    .then_some(ThreadHistoryMode::Paginated),
                ..Default::default()
            },
        })
        .await?;
    let thread = started.thread.id;
    let previous = interrupt_after_message(&mut app, &thread, mode, scenario).await?;
    drop(hold);
    // 启动阶段允许无目标的中断，不能因其碰巧中止了普通回合就获得手动继续资格。
    if scenario == Scenario::Untargeted {
        assert_rejected(&mut app, &thread, &previous, "turnNotContinuable").await?;
        assert_eq!(server.requests().await.len(), 2);
        server.shutdown().await;
        return Ok(());
    }
    if scenario == Scenario::Restart {
        assert!(
            timeout(TIMEOUT, app.shutdown_gracefully())
                .await??
                .success()
        );
        app = launch().build_initialized().await?;
        let resumed: ThreadResumeResponse = app
            .request(|request_id| ClientRequest::ThreadResume {
                request_id,
                params: ThreadResumeParams {
                    thread_id: thread.clone(),
                    cwd: Some(cwd),
                    ..Default::default()
                },
            })
            .await?;
        assert_eq!(resumed.thread.id, thread);
    }
    let successor = continue_once(&mut app, &thread, &previous).await?;
    assert_history(&mut app, &thread, &previous, &successor).await?;
    if scenario == Scenario::Revert {
        assert_revert_invalidates_stop(&mut app, &thread, &previous, &successor).await?;
    }
    assert_model_history(&server.requests().await, mode)?;
    server.shutdown().await;
    Ok(())
}

/// 使用确实能继续的线程和回合。若未知字段被静默忽略，该请求将启动下一轮。
async fn assert_injection_rejected(
    app: &mut TestAppServer,
    thread: &str,
    previous: &str,
) -> Result<()> {
    for (params, code) in [
        (
            json!({"threadId":thread,"expectedPreviousTurnId":"  "}),
            -32602,
        ),
        (
            json!({"threadId":thread,"expectedPreviousTurnId":previous,"input":[{"type":"text","text":"extra"}]}),
            -32600,
        ),
        (
            json!({"threadId":thread,"expectedPreviousTurnId":previous,"approvalPolicy":"never"}),
            -32600,
        ),
    ] {
        let id = app.send_raw_request("turn/continue", Some(params)).await?;
        let rejected = timeout(
            TIMEOUT,
            app.read_stream_until_error_message(RequestId::Integer(id)),
        )
        .await??;
        assert_eq!(rejected.error.code, code);
    }
    Ok(())
}

/// 既检查模型和持久化，也防止新回合出现只在实时通知中生成的用户气泡。
async fn completion_without_user_echo(
    app: &mut TestAppServer,
    id: &str,
) -> Result<TurnCompletedNotification> {
    let event = timeout(
        TIMEOUT,
        app.read_stream_until_matching_notification(
            "continuation or unexpected user item",
            |notification| {
                let Some(params) = notification.params.as_ref() else {
                    return false;
                };
                match notification.method.as_str() {
                    "turn/completed" => params["turn"]["id"] == id,
                    "item/started" | "item/completed" => {
                        params["turnId"] == id && params["item"]["type"] == "userMessage"
                    }
                    _ => false,
                }
            },
        ),
    )
    .await??;
    assert_eq!(event.method, "turn/completed");
    Ok(serde_json::from_value(
        event.params.context("completed turn")?,
    )?)
}

/// 回退后同一线程会复用原始中断轮的可见历史，但替换了执行历史，不得重新消费旧的继续操作。
async fn assert_revert_invalidates_stop(
    app: &mut TestAppServer,
    thread: &str,
    stopped: &str,
    successor: &str,
) -> Result<()> {
    let reverted: ThreadRevertResponse = app
        .request(|request_id| ClientRequest::ThreadRevert {
            request_id,
            params: ThreadRevertParams {
                thread_id: thread.into(),
                before_turn_id: successor.into(),
            },
        })
        .await?;
    assert_eq!(reverted.thread.id, thread);
    let page: ThreadTurnsListResponse = app
        .request(|request_id| ClientRequest::ThreadTurnsList {
            request_id,
            params: ThreadTurnsListParams {
                thread_id: thread.into(),
                defer_images: false,
                cursor: None,
                limit: None,
                sort_direction: None,
                items_view: None,
            },
        })
        .await?;
    assert_eq!(page.data.len(), 1);
    assert_eq!(page.data[0].turn.id, stopped);
    assert_eq!(page.data[0].turn.status, TurnStatus::Interrupted);
    assert_rejected(app, thread, stopped, "turnNotContinuable").await
}

/// 先尝试失效凭据和输入注入，确认拒绝不会消耗真正的手停资格。新回合必须只有一个。
async fn continue_once(app: &mut TestAppServer, thread: &str, previous: &str) -> Result<String> {
    assert_rejected(app, thread, "wrong-turn", "turnNotContinuable").await?;
    assert_injection_rejected(app, thread, previous).await?;
    let TurnContinueResponse { turn } = app
        .request(|request_id| ClientRequest::TurnContinue {
            request_id,
            params: TurnContinueParams {
                thread_id: thread.into(),
                expected_previous_turn_id: previous.into(),
            },
        })
        .await?;
    assert_ne!(turn.id, previous);
    assert_eq!(turn.root_turn_id.as_deref(), Some(previous));
    assert_eq!(turn.status, TurnStatus::InProgress);
    // 收到回执立刻重试。即使任务已在第二个请求到达前完成，同一停止凭据仍只能消费一次。
    assert_rejected(app, thread, previous, "turnNotContinuable").await?;
    let started: TurnStartedNotification =
        timeout(TIMEOUT, app.read_notification("turn/started")).await??;
    assert_eq!(started.turn.id, turn.id);
    assert_eq!(started.thread_id, thread);
    let done = completion_without_user_echo(app, &turn.id).await?;
    assert_eq!(done.turn.id, turn.id);
    assert_eq!(done.turn.status, TurnStatus::Completed);
    assert_rejected(app, thread, &turn.id, "turnNotContinuable").await?;
    Ok(turn.id)
}
