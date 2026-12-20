//! 经公共入口验证同一回合中途切模后的下一批审批取证，覆盖真实证据游标和消息板。

use super::board_host::board_host;
use crate::EvidenceCursor;
use crate::Housekeeper;
use crate::LiveDelivery;
use anyhow::Context;
use codex_features::Feature;
use codex_features::GuardianV3HousekeeperBatchLimit;
use codex_features::GuardianV3HousekeeperConfigToml;
use codex_history::CodexHarnessMetadata;
use codex_history::ResponseItemEnvelope;
use codex_history::RolloutItem;
use codex_message_board::LocalAgentMessageBoard;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::TurnSettingsUpdate;
use codex_protocol::protocol::TurnSettingsUpdateOutcome;
use codex_protocol::turn_input::TurnInputRequest;
use codex_protocol::user_input::UserInput;
use codex_thread_store::AppendThreadItemsParams;
use codex_thread_store::PersistContext;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::mount_response_once;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::sse;
use core_test_support::responses::sse_response;
use core_test_support::responses::start_mock_server;
use core_test_support::responses::user_message_item;
use core_test_support::test_codex::test_codex;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const PRO: &str = "deepseek-v4-pro";
const FLASH: &str = "deepseek-v4-flash";

/// 直接提交真实回合设置更新，等内核应用后再启动下一批取证。
async fn switch_active_step(thread: &codex_core::CodexThread) -> anyhow::Result<()> {
    let turn_id = thread.current_turn_id().await.context("active turn")?;
    let (reply, outcome) = tokio::sync::oneshot::channel();
    thread
        .submit(Op::TurnSettings {
            turn_id,
            update: TurnSettingsUpdate {
                model: Some(FLASH.into()),
                ..Default::default()
            },
            reply,
        })
        .await?;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(10), outcome).await??,
        TurnSettingsUpdateOutcome::Applied
    );
    Ok(())
}

#[tokio::test]
async fn public_housekeeper_routes_two_batches_across_live_model_switch() -> anyhow::Result<()> {
    core_test_support::skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let test = test_codex()
        .with_history_mode(ThreadHistoryMode::Paginated)
        .with_model_info_override(FLASH, |_| {})
        .with_model_info_override(PRO, |_| {})
        .with_config(|config| {
            config
                .features
                .enable(Feature::StepModelSwitching)
                .expect("step switching");
        })
        .build_with_auto_env(&server)
        .await?;
    let root = test.session_configured.thread_id;
    let history = &test.thread_store;
    history
        .persist_thread(root, PersistContext::Standard)
        .await?;
    history.flush_thread(root).await?;
    let cursor = EvidenceCursor::from_now(history.as_ref(), root).await?;
    let items = [(1, "first evidence"), (2, "second evidence")]
        .into_iter()
        .map(|(order, text)| {
            RolloutItem::ResponseItem(ResponseItemEnvelope {
                item: user_message_item(text),
                metadata: Some(CodexHarnessMetadata {
                    user_input_order: Some(order),
                    ..Default::default()
                }),
            })
        })
        .collect();
    history
        .append_items(AppendThreadItemsParams {
            thread_id: root,
            items,
        })
        .await?;
    history.flush_thread(root).await?;
    let snapshot = cursor.capture(history.as_ref()).await?;
    assert_eq!(snapshot.records().len(), 2);
    // 先固定证据范围，再让真实主请求保持处理中，排除本轮新增原文对批次边界的影响。
    let main = mount_response_once(
        &server,
        sse_response(sse(vec![ev_completed("main")])).set_delay(Duration::from_secs(60)),
    )
    .await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "in progress".into(),
            text_elements: vec![],
        }]))
        .await?;
    tokio::time::timeout(Duration::from_secs(15), main.wait_for_request(0)).await?;
    assert_eq!(main.single_request().body_json()["model"], PRO);
    let replies = snapshot
        .records()
        .iter()
        .map(|record| {
            let reply = json!({
                "routes":[{"id":record.id.ordinal, "channels":["scope"]}],
                "descriptions":[{"channel":"scope","description":"Approved scope"}]
            });
            sse(vec![
                ev_assistant_message("routing", &reply.to_string()),
                ev_completed("routing"),
            ])
        })
        .collect();
    let calls = mount_sse_sequence(&server, replies).await;
    let board = LocalAgentMessageBoard::open_in_memory(
        &crate::local_board_options(),
        root.into(),
        board_host(root),
    )
    .await?;
    let mut worker = Housekeeper::new(
        Arc::new(board),
        Arc::new(LiveDelivery::from_cursor(cursor)),
        &test.codex,
        &test.thread_manager,
        &GuardianV3HousekeeperConfigToml {
            batch_limit: Some(GuardianV3HousekeeperBatchLimit::Messages(NonZeroU32::MIN)),
            ..Default::default()
        },
    )
    .await?;
    let cancel = CancellationToken::new();
    assert_eq!(worker.route_next(&snapshot, &cancel).await?, 1);
    assert_eq!(worker.cursor().pending(&snapshot)?.len(), 1);
    switch_active_step(&test.codex).await?;
    assert_eq!(worker.route_next(&snapshot, &cancel).await?, 1);
    assert!(worker.cursor().pending(&snapshot)?.is_empty());
    assert_eq!(worker.route_next(&snapshot, &cancel).await?, 0);
    let requests = calls.requests();
    assert_eq!(requests.len(), 2);
    let before = requests[0].body_json();
    let after = requests[1].body_json();
    assert!(after["input"].to_string().contains("second evidence"));
    assert!(after["input"].to_string().contains("Approved scope"));
    // 同一个测试在两个独立进程中验证宿主开关，不修改其他并发测试的环境。
    if std::env::var_os("AICODEX_GUARDIAN_FOLLOW_MODEL").as_deref()
        == Some(std::ffi::OsStr::new("1"))
    {
        assert_eq!(before["model"], PRO);
        assert_eq!(after["model"], FLASH);
        assert_ne!(before["prompt_cache_key"], after["prompt_cache_key"]);
        assert!(!after["input"].to_string().contains("first evidence"));
    } else {
        assert_eq!(before["model"], "gpt-5.6-luna");
        assert_eq!(after["model"], "gpt-5.6-luna");
        assert_eq!(before["prompt_cache_key"], after["prompt_cache_key"]);
    }
    test.codex.shutdown_and_wait().await?;
    Ok(())
}
