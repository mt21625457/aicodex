//! 按监听器真实顺序验证快照，状态查询不能把后台恢复伪装成已完成。
use super::ThreadState;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::Turn;
use codex_app_server_protocol::TurnCompletedNotification;
use codex_app_server_protocol::TurnItemsView;
use codex_app_server_protocol::TurnStartedNotification;
use codex_app_server_protocol::TurnStatus;
use codex_protocol::protocol::AgentMessageContentDeltaEvent;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::StreamErrorEvent;
use codex_protocol::protocol::TurnStartedEvent;
use codex_protocol::stream_recovery::StreamRecovery;

impl ThreadState {
    /// Feed the raw event and the canonical notification in listener order.
    pub(super) fn track_listener_event(&mut self, id: &str, event: &EventMsg) {
        self.track_current_turn_event(id, event);
        let (status, started_at) = match event {
            EventMsg::TurnStarted(start) => (TurnStatus::InProgress, start.started_at),
            EventMsg::TurnComplete(done) => (TurnStatus::Completed, done.started_at),
            EventMsg::TurnAborted(done) => (TurnStatus::Interrupted, done.started_at),
            _ => return,
        };
        let turn = Turn {
            id: id.into(),
            client_turn_id: None,
            root_turn_id: None,
            items: vec![],
            items_view: TurnItemsView::NotLoaded,
            status,
            error: None,
            started_at,
            completed_at: None,
            duration_ms: None,
        };
        let thread_id = "thread".into();
        self.observe_server_notification(&if matches!(event, EventMsg::TurnStarted(_)) {
            ServerNotification::TurnStarted(TurnStartedNotification { thread_id, turn })
        } else {
            ServerNotification::TurnCompleted(TurnCompletedNotification { thread_id, turn })
        });
    }
}

fn start(turn: &str) -> EventMsg {
    EventMsg::TurnStarted(TurnStartedEvent {
        client_turn_id: None,
        turn_attribution: None,
        root_turn_id: None,
        turn_id: turn.into(),
        trace_id: None,
        started_at: Some(1),
        model_context_window: None,
        collaboration_mode_kind: Default::default(),
    })
}
fn aborted(turn: &str) -> EventMsg {
    EventMsg::TurnAborted(
        serde_json::from_value(serde_json::json!({"turn_id": turn, "reason": "interrupted"}))
            .unwrap(),
    )
}
fn retry() -> EventMsg {
    EventMsg::StreamError(StreamErrorEvent {
        message: "retry".into(),
        codex_error_info: None,
        additional_details: None,
        recovery: Some(StreamRecovery {
            can_retry_now: Some(true),
            extra: Default::default(),
            request_id: "local-request".into(),
            attempt: 1,
            max_attempts: Some(3),
            retry_at_ms: 2000,
            budget_deadline_ms: 3000,
            reason: "connection".into(),
        }),
    })
}
fn delta(turn: &str) -> EventMsg {
    EventMsg::AgentMessageContentDelta(AgentMessageContentDeltaEvent {
        thread_id: "thread".into(),
        turn_id: turn.into(),
        item_id: "item".into(),
        delta: "ok".into(),
        phase: None,
    })
}

#[test]
fn recovery_snapshot_survives_queries_but_not_real_progress() {
    let mut state = ThreadState::default();
    state.track_listener_event("turn", &start("turn"));
    state.track_listener_event("turn", &retry());
    assert_eq!(
        state.runtime_lifecycle_snapshot().recovery.unwrap().attempt,
        1
    );
    assert!(state.runtime_lifecycle_snapshot().recovery.is_some());
    state.track_listener_event("old", &delta("old"));
    assert!(state.runtime_lifecycle_snapshot().recovery.is_some());
    state.track_listener_event("turn", &delta("turn"));
    assert!(state.runtime_lifecycle_snapshot().recovery.is_none());
}

#[test]
fn replacement_and_listener_shutdown_clear_recovery() {
    let mut state = ThreadState::default();
    state.track_listener_event("turn", &start("turn"));
    state.track_listener_event("turn", &retry());
    state.track_listener_event("new", &start("new"));
    state.track_listener_event("turn", &retry());
    assert!(state.runtime_lifecycle_snapshot().recovery.is_none());
    state.track_listener_event("new", &retry());
    state.track_listener_event("turn", &aborted("turn"));
    let snapshot = state.runtime_lifecycle_snapshot();
    assert_eq!(snapshot.active_turn_id.as_deref(), Some("new"));
    assert!(snapshot.recovery.is_some());
    state.clear_listener();
    assert!(state.runtime_lifecycle_snapshot().recovery.is_none());
}

#[test]
fn concurrent_tool_completion_does_not_claim_provider_recovered() {
    use codex_protocol::items::FunctionCallOutputItem;
    use codex_protocol::items::TurnItem;
    use codex_protocol::models::FunctionCallOutputBody;
    use codex_protocol::protocol::ItemCompletedEvent;
    let mut state = ThreadState::default();
    state.track_listener_event("turn", &start("turn"));
    state.track_listener_event("turn", &retry());
    let completed = EventMsg::ItemCompleted(ItemCompletedEvent {
        thread_id: codex_protocol::ThreadId::new(),
        turn_id: "turn".into(),
        item: TurnItem::FunctionCallOutput(FunctionCallOutputItem {
            id: "tool".into(),
            name: "shell".into(),
            is_steer: false,
            kind: None,
            namespace: None,
            output: FunctionCallOutputBody::Text("done".into()),
        }),
        content_token_count: None,
        started_at_ms: None,
        completed_at_ms: 2000,
    });
    state.track_listener_event("turn", &completed);
    assert!(state.runtime_lifecycle_snapshot().recovery.is_some());
}

#[test]
fn terminal_turn_cannot_be_reopened_by_late_retry_evidence() {
    let mut state = ThreadState::default();
    state.track_listener_event("turn", &start("turn"));
    state.track_listener_event("turn", &retry());
    // A read may arrive before turn/completed while the listener awaits a receipt.
    state.track_current_turn_event("turn", &aborted("turn"));
    let during_receipt = state.runtime_lifecycle_snapshot();
    assert_eq!(
        during_receipt.last_terminal_turn_id.as_deref(),
        Some("turn")
    );
    assert!(during_receipt.active_turn_id.is_none());
    assert!(during_receipt.recovery.is_none());
    state.track_listener_event("turn", &retry());
    let snapshot = state.runtime_lifecycle_snapshot();
    assert!(snapshot.recovery.is_none());
    assert!(snapshot.active_turn_id.is_none());
}

#[test]
fn tool_input_generation_clears_retry_but_cleanup_does_not() {
    use codex_protocol::tool_input_progress::ToolInputProgressEvent;
    let mut state = ThreadState::default();
    state.track_listener_event("turn", &start("turn"));
    state.track_listener_event("turn", &retry());
    let progress = |finished| {
        EventMsg::ToolInputProgress(ToolInputProgressEvent {
            item_id: "tool".into(),
            input_bytes: 0,
            finished,
        })
    };
    // finished 同时用于错误清理，不能被当成连接恢复；新调用的零字节开始则是实际流事件。
    state.track_listener_event("turn", &progress(true));
    assert!(state.runtime_lifecycle_snapshot().recovery.is_some());
    state.track_listener_event("old", &progress(false));
    assert!(state.runtime_lifecycle_snapshot().recovery.is_some());
    state.track_listener_event("turn", &progress(false));
    assert!(state.runtime_lifecycle_snapshot().recovery.is_none());
}

/// 只有匹配的受理回执能消费计划。轮次仍活动，之后的恢复照常发布。
#[test]
fn accepted_wake_consumes_only_the_matching_retry_plan() {
    let mut state = ThreadState::default();
    state.track_listener_event("turn", &start("turn"));
    state.track_listener_event("turn", &retry());
    state.consume_retry_plan("old", "local-request", 1);
    state.consume_retry_plan("turn", "old", 1);
    state.consume_retry_plan("turn", "local-request", 2);
    assert!(state.runtime_lifecycle_snapshot().recovery.is_some());
    state.consume_retry_plan("turn", "local-request", 1);
    let snapshot = state.runtime_lifecycle_snapshot();
    assert!(snapshot.recovery.is_none());
    assert_eq!(snapshot.active_turn_id.as_deref(), Some("turn"));
    state.track_listener_event("turn", &retry());
    assert!(state.runtime_lifecycle_snapshot().recovery.is_some());
}
