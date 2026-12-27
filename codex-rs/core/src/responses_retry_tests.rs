use super::ResponsesStreamRequest;
use super::ResponsesStreamRetryState;
use super::handle_response_stream_error;
use super::log_retry;
use crate::realtime_history::RealtimeHistoryState;
use crate::session::step_context::StepContext;
use crate::session::tests::make_session_and_context;
use crate::session::tests::update_turn_settings_for_test;
use codex_analytics::CompactionPhase;
use codex_http_client::HttpError;
use codex_http_client::RetryAfter;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::ConnectionFailedError;
use codex_protocol::error::ProviderRejection;
use codex_protocol::error::ResponseStreamFailed;
use codex_protocol::error::RetryLimitReachedError;
use codex_protocol::error::UnexpectedResponseError;
use codex_protocol::error::UsageLimitReachedError;
use http::StatusCode;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tracing_test::internal::MockWriter;

#[test]
fn invalid_provider_requests_cannot_be_replayed_by_steering_or_compaction() {
    for error in [
        CodexErr::InvalidRequest("synthetic rejected tool schema".into()),
        CodexErr::MalformedProviderResponse("synthetic malformed output item".into()),
    ] {
        assert!(super::is_terminal_sampling_outcome(&error));
    }
    assert!(!super::is_terminal_sampling_outcome(&CodexErr::Stream(
        "synthetic disconnect".into()
    )));
}

#[test]
fn quota_and_explicit_retry_rejections_block_steering_and_model_fallback() {
    for error in [
        CodexErr::QuotaExceeded,
        CodexErr::UsageNotIncluded,
        CodexErr::UsageLimitReached(UsageLimitReachedError {
            plan_type: None,
            resets_at: None,
            limit_window_minutes: Some(300),
            rate_limits: None,
            promo_message: None,
            rate_limit_reached_type: None,
        }),
        CodexErrorDetails::StrongSessionRequired(ProviderRejection::Stream("Sign in again".into()))
            .into(),
        CodexErr::ServerOverloaded.without_retry(),
        CodexErr::Stream("synthetic disconnect".into()).without_retry(),
    ] {
        assert!(super::is_terminal_sampling_outcome(&error));
    }
    for error in [
        CodexErr::ServerOverloaded,
        CodexErr::RetryLimit(RetryLimitReachedError {
            status: StatusCode::TOO_MANY_REQUESTS,
            request_id: None,
        }),
    ] {
        assert!(!super::is_terminal_sampling_outcome(&error));
    }
}

#[test_case::test_case(ResponsesStreamRequest::Sampling; "sampling")]
#[test_case::test_case(ResponsesStreamRequest::LocalCompaction(CompactionPhase::PreTurn); "local compaction")]
#[test_case::test_case(ResponsesStreamRequest::RemoteCompactionV2(CompactionPhase::PreTurn); "remote compaction")]
#[tokio::test]
async fn exhausted_http_model_preserves_gpt_websockets_and_server_advice(
    request: ResponsesStreamRequest,
) {
    let (session, mut turn) = make_session_and_context().await;
    let mut provider = turn.provider.info().clone();
    provider.supports_websockets = true;
    provider.stream_max_retries = Some(5);
    turn.provider = codex_model_provider::create_model_provider(provider, None);
    let mut client = session
        .services
        .model_client
        .new_session_for_provider(Arc::clone(&turn.provider));
    // The step model changed mid-turn. Each retry must check the model
    // actually used for the failed request, even on a shared gateway.
    let (initial_model, step_model, retries) = match request {
        ResponsesStreamRequest::Sampling => ("gpt-5.5", "grok-4.5", 1),
        _ => ("deepseek-v4-flash", "gpt-5.5", 5),
    };
    update_turn_settings_for_test(&mut turn, |settings| {
        Arc::make_mut(&mut settings.model_info).slug = initial_model.to_owned();
    });
    let mut step = StepContext::for_test(Arc::new(turn));
    let settings = Arc::make_mut(&mut Arc::make_mut(&mut step).settings);
    Arc::make_mut(&mut settings.model_info).slug = step_model.to_owned();
    let mut state = ResponsesStreamRetryState {
        retries,
        ..Default::default()
    };
    assert!(client.responses_websocket_enabled_for_model("gpt-5.5"));
    tokio::time::pause();
    let advice = RetryAfter::from_delay(Duration::from_secs(10)).unwrap();
    let error = handle_response_stream_error(
        &mut state,
        CodexErr::ServerOverloaded.with_retry_after(advice),
        &mut client,
        &session,
        &step,
        request,
    )
    .await
    .expect_err("the HTTP model has exhausted its retry budget");
    assert_eq!(error.to_string(), CodexErr::ServerOverloaded.to_string());
    assert_eq!(state.retries, retries);
    assert!(client.responses_websocket_enabled_for_model("gpt-5.5"));
    let exhausted = session
        .services
        .thread_extension_data
        .get::<super::ExhaustedResponseRetry>()
        .expect("retain the server deadline for outer recovery");
    assert_eq!(exhausted.turn_id, step.turn.sub_id);
    assert_eq!(exhausted.retry_at, Some(advice.deadline()));
}

/// 统一通过 Session 发布 typed error，长短等待不再改变恢复原因。
#[tokio::test(start_paused = true)]
async fn server_directed_wait_preserves_overload_and_rate_limit_classification() {
    for seconds in [2, 300] {
        let advice = RetryAfter::from_delay(Duration::from_secs(seconds)).unwrap();
        let limit = CodexErr::RetryLimit(RetryLimitReachedError {
            status: StatusCode::TOO_MANY_REQUESTS,
            request_id: None,
        });
        assert_eq!(
            super::recovery_reason(&limit.with_retry_after(advice)),
            "rate_limit"
        );
        assert_eq!(
            super::recovery_reason(&CodexErr::ServerOverloaded.with_retry_after(advice)),
            "capacity"
        );
    }
}

#[test_case::test_case(ResponsesStreamRequest::Sampling; "sampling")]
#[test_case::test_case(ResponsesStreamRequest::LocalCompaction(CompactionPhase::PreTurn); "local compaction")]
#[tokio::test]
async fn retry_logs_context_without_provider_details(request: ResponsesStreamRequest) {
    let (_session, turn_context) = make_session_and_context().await;
    let buffer: &'static std::sync::Mutex<Vec<u8>> =
        Box::leak(Box::new(std::sync::Mutex::new(Vec::new())));
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(MockWriter::new(buffer))
        .finish();
    let _subscriber_guard = tracing::subscriber::set_default(subscriber);

    let err = CodexErr::UnexpectedStatus(UnexpectedResponseError {
        status: StatusCode::BAD_GATEWAY,
        body: "private response body".into(),
        user_message: None,
        url: Some("https://provider.test/responses?api_key=private-key".into()),
        cf_ray: None,
        request_id: None,
        identity_authorization_error: None,
        identity_error_code: None,
    });
    log_retry(
        request,
        &turn_context,
        &err,
        /*retries*/ 2,
        /*max_retries*/ 5,
        Duration::from_secs(1),
    );

    let logs = String::from_utf8(
        buffer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone(),
    )
    .expect("retry log should be valid utf-8");
    assert!(logs.contains(&format!("request={request:?}")));
    assert!(logs.contains(&format!("turn_id={}", turn_context.sub_id)));
    assert!(logs.contains("retries=2"));
    assert!(logs.contains("max_retries=5"));
    assert!(logs.contains("delay=1s"));
    assert!(logs.contains("error_kind=\"unexpected_status\""));
    assert!(logs.contains("http_status_code=502"));
    assert!(!logs.contains("private-key"));
    assert!(!logs.contains("private response body"));
}

#[tokio::test]
async fn websocket_recovery_waits_for_server_deadline_and_next_request() {
    let (session, turn) = make_session_and_context().await;
    let client = &session.services.model_client;
    let mut stream = client.new_session();
    tokio::time::pause();
    let advice = RetryAfter::from_delay(Duration::from_mins(10)).expect("retry deadline");
    let error = CodexErr::ServerOverloaded.with_retry_after(advice);
    assert!(stream.try_switch_fallback_transport(&turn.session_telemetry, &error));

    tokio::time::advance(Duration::from_mins(5)).await;
    client.retry_websocket_at_request_start();
    assert!(!client.responses_websocket_enabled());

    tokio::time::advance(Duration::from_mins(5)).await;
    // A 426 on the HTTP POST is not a WebSocket handshake rejection.
    let http_error = CodexErr::UnexpectedStatus(UnexpectedResponseError {
        status: StatusCode::UPGRADE_REQUIRED,
        body: String::new(),
        user_message: None,
        url: None,
        cf_ray: None,
        request_id: None,
        identity_authorization_error: None,
        identity_error_code: None,
    });
    assert!(!stream.try_switch_fallback_transport(&turn.session_telemetry, &http_error));
    assert!(!client.responses_websocket_enabled());
    client.retry_websocket_at_request_start();
    assert!(client.responses_websocket_enabled());
}

/// Time spent reporting a retry must count toward the server's original deadline.
#[tokio::test]
#[expect(
    clippy::await_holding_invalid_type,
    reason = "test holds the event-delivery lock to delay notification while virtual time advances"
)]
async fn stream_retry_preserves_deadline_across_delayed_notification() {
    let (mut session, turn_context) = make_session_and_context().await;
    let step_context = StepContext::for_test(Arc::new(turn_context));
    session.realtime_history = Some(Mutex::new(RealtimeHistoryState::default()));
    let mut client_session = session.services.model_client.new_session();
    // 首次重试在 release/debug 都必须发布通知，锁模拟延迟交付。
    let mut retry_state = ResponsesStreamRetryState {
        retries: 0,
        ..Default::default()
    };

    tokio::time::pause();
    let advice = RetryAfter::from_delay(Duration::from_secs(10)).expect("retry deadline");
    tokio::time::advance(Duration::from_secs(4)).await;

    // Hold the event-delivery lock so reporting the error consumes part of the deadline.
    let history_guard = session.realtime_history.as_ref().unwrap().lock().await;
    let retry = handle_response_stream_error(
        &mut retry_state,
        CodexErr::InternalServerError.with_retry_after(advice),
        &mut client_session,
        &session,
        &step_context,
        ResponsesStreamRequest::Sampling,
    );
    tokio::pin!(retry);
    assert!(futures::poll!(&mut retry).is_pending());
    tokio::time::advance(Duration::from_secs(4)).await;
    drop(history_guard);

    assert!(futures::poll!(&mut retry).is_pending());
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(futures::poll!(&mut retry).is_pending());
    retry.await.expect("retry should be allowed");
    // Tokio rounds timer deadlines up to the next millisecond.
    let resumed_at = Instant::now();
    assert!(
        (advice.deadline()..=advice.deadline() + Duration::from_millis(1)).contains(&resumed_at),
        "retry resumed at {resumed_at:?}, expected {advice:?}"
    );
}

/// 恢复预算耗尽后不能继续等待或因切换传输重新获得预算。
#[tokio::test]
async fn expired_recovery_budget_returns_original_error_without_retry() {
    let (session, turn_context) = make_session_and_context().await;
    let step_context = StepContext::for_test(Arc::new(turn_context));
    let mut client = session.services.model_client.new_session();
    tokio::time::pause();
    let started_at = Instant::now();
    tokio::time::advance(super::MAX_RECOVERY_WAIT).await;
    let mut state = ResponsesStreamRetryState {
        recovery_started_at: Some(started_at),
        ..Default::default()
    };
    let result = handle_response_stream_error(
        &mut state,
        CodexErr::Stream("synthetic disconnect".into()),
        &mut client,
        &session,
        &step_context,
        ResponsesStreamRequest::Sampling,
    )
    .await;
    assert!(result.is_err());
    assert_eq!(state.retries, 0);
    assert_eq!(state.connection_retries, 0);
}

/// 超预算的 Retry-After 必须返回失败，不能提前请求或无限等候。
#[tokio::test]
async fn server_retry_deadline_cannot_extend_recovery_budget() {
    tokio::time::pause();
    let mut state = ResponsesStreamRetryState::default();
    let advice = RetryAfter::from_delay(super::MAX_RECOVERY_WAIT + Duration::from_secs(1));
    assert!(
        state
            .recovery_deadline(Duration::from_secs(1), advice)
            .is_none()
    );
}

#[tokio::test(start_paused = true)]
async fn local_compaction_rejects_backoff_that_cannot_reserve_next_attempt() {
    let watchdog = crate::compaction_watchdog::CompactionWatchdog::new();
    tokio::time::advance(Duration::from_secs(170)).await;
    let retry_at = Instant::now() + Duration::from_secs(11);
    let result = super::wait_to_retry(Some(&watchdog), retry_at, async {
        panic!("over-budget backoff must not start");
    })
    .await;
    let error = result.unwrap_err();
    let codex_protocol::protocol::CodexErrorInfo::CompactionTimeout {
        context: Some(context),
    } = error.to_codex_protocol_error()
    else {
        panic!("expected a typed compaction timeout; got {error}");
    };
    assert_eq!(
        context.kind,
        codex_protocol::compaction_error::CompactionTimeoutKind::RetryBudget
    );
}

/// 网络恢复也必须遵守服务端 Retry-After，不能用本地五秒退避提前重发。
#[tokio::test]
async fn connection_retry_honors_server_advice_without_shortening_local_backoff() {
    tokio::time::pause();
    let state = ResponsesStreamRetryState::default();
    let now = Instant::now();
    let later = RetryAfter::from_delay(Duration::from_secs(30));
    assert_eq!(
        state.connection_retry_at(now, later),
        now + Duration::from_secs(30)
    );
    let earlier = RetryAfter::from_delay(Duration::from_secs(1));
    assert_eq!(
        state.connection_retry_at(now, earlier),
        now + Duration::from_secs(5)
    );
}

#[test]
fn desktop_wake_only_shortens_typed_network_backoff_without_server_advice() {
    let connection_failure = || {
        CodexErr::ConnectionFailed(ConnectionFailedError {
            source: HttpError::Timeout,
        })
    };
    let stream_failure = CodexErrorDetails::ResponseStreamFailed(ResponseStreamFailed {
        source: HttpError::Timeout,
        request_id: None,
    })
    .into();
    assert!(super::eligible_for_desktop_wake(&connection_failure()));
    assert!(super::eligible_for_desktop_wake(&stream_failure));

    let advice = RetryAfter::from_delay(Duration::from_secs(30)).expect("retry deadline");
    for err in [
        connection_failure().with_retry_after(advice),
        CodexErr::InternalServerError,
        CodexErrorDetails::ContentFilter.into(),
        CodexErr::Stream("provider stream error".to_string()),
        CodexErr::ServerOverloaded.with_retry_after(advice),
        CodexErrorDetails::RateLimitExceeded("rate limited".to_string()).into(),
    ] {
        assert!(!super::eligible_for_desktop_wake(&err), "{err}");
    }
}

#[tokio::test]
async fn recovery_metadata_preserves_request_identity_and_reports_real_deadlines() {
    let state = ResponsesStreamRetryState::default();
    let now = Instant::now();
    let status = state.recovery_status(
        2,
        Some(4),
        now + Duration::from_secs(10),
        now + Duration::from_secs(60),
        "connection",
    );
    assert_eq!(status.attempt, 2);
    assert_eq!(status.max_attempts, Some(4));
    assert!((49_999..=50_001).contains(&(status.budget_deadline_ms - status.retry_at_ms)));
    let switched = state.recovery_status(5, None, now, now + Duration::from_secs(60), "transport");
    assert_eq!(switched.request_id, status.request_id);
    assert_eq!(switched.max_attempts, None);
    assert_ne!(
        ResponsesStreamRetryState::default().request_id,
        status.request_id
    );
}

/// 通知交付阻塞跨过总预算后，必须返回原错误，不能再准入请求。
#[tokio::test]
#[expect(
    clippy::await_holding_invalid_type,
    reason = "用交付锁模拟预算期间通知阻塞"
)]
async fn notification_delay_cannot_admit_retry_after_budget_expires() {
    for branch in ["sampling", "connection", "transport"] {
        let (mut session, turn_context) = make_session_and_context().await;
        let step_context = StepContext::for_test(Arc::new(turn_context));
        session.realtime_history = Some(Mutex::new(RealtimeHistoryState::default()));
        let mut client = session.services.model_client.new_session();
        let mut state = ResponsesStreamRetryState::default();
        tokio::time::pause();
        let deadline = Instant::now() + super::MAX_RECOVERY_WAIT;
        let advice = RetryAfter::from_delay(Duration::from_secs(10)).unwrap();
        let history_guard = session.realtime_history.as_ref().unwrap().lock().await;
        // 三条等待路径共用真实交付阻塞，确保都在唤醒后执行预算准入检查。
        let retry = async {
            let error = CodexErr::InternalServerError.with_retry_after(advice);
            match branch {
                "connection" => {
                    super::retry_connection(
                        &mut state,
                        &session,
                        &step_context.turn,
                        error,
                        deadline,
                        codex_client::RetryOperation::Sampling,
                        None,
                    )
                    .await
                }
                "transport" => {
                    super::retry_after_transport_switch(
                        &state,
                        &session,
                        &step_context.turn,
                        error,
                        Some(advice),
                        deadline,
                    )
                    .await
                }
                _ => {
                    handle_response_stream_error(
                        &mut state,
                        error,
                        &mut client,
                        &session,
                        &step_context,
                        ResponsesStreamRequest::Sampling,
                    )
                    .await
                }
            }
        };
        tokio::pin!(retry);
        assert!(futures::poll!(&mut retry).is_pending());
        tokio::time::advance(super::MAX_RECOVERY_WAIT).await;
        drop(history_guard);
        let error = retry.await.expect_err("过期通知不能触发新请求");
        assert_eq!(error.to_string(), CodexErr::InternalServerError.to_string());
        assert_eq!(error.retry_after().unwrap().deadline(), advice.deadline());
        tokio::time::resume();
    }
}

/// 进程休眠造成退避唤醒超过预算时，也不能再发送请求。
#[tokio::test]
async fn backoff_wakeup_after_deadline_returns_original_error() {
    let (session, turn_context) = make_session_and_context().await;
    let step_context = StepContext::for_test(Arc::new(turn_context));
    let mut client = session.services.model_client.new_session();
    let mut state = ResponsesStreamRetryState::default();
    tokio::time::pause();
    let retry = handle_response_stream_error(
        &mut state,
        CodexErr::InternalServerError,
        &mut client,
        &session,
        &step_context,
        ResponsesStreamRequest::Sampling,
    );
    tokio::pin!(retry);
    assert!(futures::poll!(&mut retry).is_pending());
    tokio::time::advance(super::MAX_RECOVERY_WAIT).await;
    assert_eq!(
        retry.await.unwrap_err().to_string(),
        CodexErr::InternalServerError.to_string()
    );
}

/// 点击只释放原请求的等待。旧轮、旧请求、旧次数及重复点击不能触发额外采样。
#[tokio::test]
async fn local_backoff_accepts_one_matching_wake_before_deadline() {
    use crate::RetryNowStatus::Accepted;
    use crate::RetryNowStatus::Stale;
    let (session, turn) = make_session_and_context().await;
    let step = StepContext::for_test(Arc::new(turn));
    let mut client = session.services.model_client.new_session();
    let mut state = ResponsesStreamRetryState::default();
    let request = state.request_id.clone();
    let turn = &step.turn.sub_id;
    tokio::time::pause();
    let start = Instant::now();
    {
        let retry = handle_response_stream_error(
            &mut state,
            CodexErr::InternalServerError,
            &mut client,
            &session,
            &step,
            ResponsesStreamRequest::Sampling,
        );
        tokio::pin!(retry);
        assert!(futures::poll!(&mut retry).is_pending());
        let waits = &session.retry_waits;
        assert_eq!(waits.wake("old", &request, 1), Stale);
        assert_eq!(waits.wake(turn, "old", 1), Stale);
        assert_eq!(waits.wake(turn, &request, 2), Stale);
        assert_eq!(waits.wake(turn, &request, 1), Accepted);
        assert_eq!(waits.wake(turn, &request, 1), Stale);
        retry.await.expect("唤醒原请求");
    }
    assert_eq!(state.retries, 1);
    assert_eq!(Instant::now(), start);
    assert_eq!(session.retry_waits.wake(turn, &request, 1), Stale);
}

/// 同一个五分钟计划，自动等待不能提前，点击只唤醒当前这一次，取消立即撤销登记。
#[test_case::test_case("manual")]
#[test_case::test_case("automatic")]
#[test_case::test_case("cancel")]
#[tokio::test]
async fn server_deadline_applies_only_to_automatic_retry(action: &str) {
    use crate::RetryNowStatus::Accepted;
    use crate::RetryNowStatus::Stale;
    let (session, turn) = make_session_and_context().await;
    let step = StepContext::for_test(Arc::new(turn));
    let mut client = session.services.model_client.new_session();
    let mut state = ResponsesStreamRetryState::default();
    let request = state.request_id.clone();
    let turn = &step.turn.sub_id;
    tokio::time::pause();
    let advice = RetryAfter::from_delay(Duration::from_secs(300)).unwrap();
    {
        let retry = handle_response_stream_error(
            &mut state,
            CodexErr::ServerOverloaded.with_retry_after(advice),
            &mut client,
            &session,
            &step,
            ResponsesStreamRequest::Sampling,
        );
        tokio::pin!(retry);
        assert!(futures::poll!(&mut retry).is_pending());
        tokio::time::advance(Duration::from_secs(8)).await;
        assert!(futures::poll!(&mut retry).is_pending());
        match action {
            "manual" => {
                let clicked_at = Instant::now();
                assert_eq!(session.retry_waits.wake(turn, &request, 1), Accepted);
                assert_eq!(session.retry_waits.wake(turn, &request, 1), Stale);
                retry.await.expect("立即继续原轮");
                assert_eq!(Instant::now(), clicked_at);
            }
            "automatic" => {
                retry.await.expect("到期后自动恢复");
                assert!(Instant::now() >= advice.deadline());
            }
            "cancel" => (),
            _ => unreachable!(),
        }
    }
    assert_eq!(session.retry_waits.wake(turn, &request, 1), Stale);
}

#[test]
fn structured_error_preserves_capacity_gateway_limits_and_timeout() {
    use super::recovery_reason;
    assert_eq!(recovery_reason(&CodexErr::ServerOverloaded), "capacity");
    assert_eq!(
        recovery_reason(
            &codex_protocol::error::CodexErrorDetails::PolicyCapacityUnavailable.into()
        ),
        "capacity"
    );
    assert_eq!(
        recovery_reason(&CodexErr::Stream("503".into())),
        "connection"
    );
    assert_eq!(recovery_reason(&CodexErr::RequestTimeout), "timeout");
    for (code, reason) in [
        (502, "gateway"),
        (503, "gateway"),
        (504, "gateway"),
        (429, "rate_limit"),
        (408, "timeout"),
    ] {
        let err = CodexErr::UnexpectedStatus(UnexpectedResponseError {
            status: http::StatusCode::from_u16(code).unwrap(),
            body: String::new(),
            user_message: None,
            url: None,
            cf_ray: None,
            request_id: None,
            identity_authorization_error: None,
            identity_error_code: None,
        });
        assert_eq!(recovery_reason(&err), reason);
    }
}
