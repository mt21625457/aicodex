//! Shared retry and transport fallback decisions for Responses requests.
//! Required compaction shares sampling's retry policy. Optional post-turn work stays bounded.
//! Content-filter guidance is recorded for sampling requests before retry decisions.
//! Server advice controls automatic timing. Explicit wakes preserve retry limits.

use std::time::Duration;

use crate::client::ModelClientSession;
use crate::compaction_watchdog::CompactionWatchdog;
use crate::context::ContentFilterGuidance;
use crate::context::ContextualUserFragment;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use chrono::DurationRound;
use chrono::TimeDelta;
use chrono::Utc;
use codex_analytics::CompactionPhase;
use codex_client::RetryOperation;
use codex_features::Feature;
use codex_http_client::RetryAfter;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrKind;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::protocol::ErrorEvent;
use http::StatusCode;
use tokio::time::Instant;
use tracing::warn;

// 恢复预算从首次可重试失败开始，跨传输切换保留；不限制正常工具执行时间。
const MAX_RECOVERY_WAIT: Duration = Duration::from_secs(15 * 60);
const INITIAL_CONNECTION_RETRY_DELAY: Duration = Duration::from_secs(5);
const MAX_CONNECTION_RETRY_DELAY: Duration = Duration::from_secs(60);
const MAX_POST_TURN_REMOTE_COMPACTION_RETRIES: u64 = 2;

#[derive(Debug, Clone, Copy)]
pub(crate) enum ResponsesStreamRequest {
    Sampling,
    LocalCompaction(CompactionPhase),
    RemoteCompactionV2(CompactionPhase),
}

pub(crate) fn terminal_error_event(err: &CodexErr, message_prefix: Option<String>) -> ErrorEvent {
    let mut error_event = err.to_error_event(message_prefix);
    if let CodexErrorDetails::RetryLimit(limit) = err.details()
        && limit.status == StatusCode::TOO_MANY_REQUESTS
    {
        // This message is replayed on resume, so keep the deadline independent of display time.
        if let Some(delay) = err.server_retry_delay().filter(|delay| !delay.is_zero())
            && let Ok(delay) = TimeDelta::from_std(delay)
            && let Some(deadline) = Utc::now().checked_add_signed(delay)
            && let Ok(deadline) = deadline.duration_round_up(TimeDelta::seconds(1))
        {
            let retry_at = deadline.format("%Y-%m-%d %H:%M:%S UTC");
            error_event
                .message
                .push_str(&format!(". Try again at {retry_at}."));
        } else {
            error_event.message.push_str(
                ". Try again later. If this keeps happening, check your provider's rate limits.",
            );
        }
    }
    error_event
}

/// A new generation cannot repair a terminal provider response or settle the
/// previous attempt's bill. Preserve these outcomes across transport retries,
/// same-turn steering, and compaction's fallback to another model.
pub(crate) fn is_terminal_sampling_outcome(error: &CodexErr) -> bool {
    error.retry_disabled()
        || matches!(
            error.details(),
            CodexErrorDetails::ResponseIncomplete(_)
                | CodexErrorDetails::InvalidRequest(_)
                | CodexErrorDetails::MalformedProviderResponse(_)
                | CodexErrorDetails::UsageAccountingFailed(_)
                | CodexErrorDetails::StrongSessionRequired(_)
                | CodexErrorDetails::SessionBudgetExceeded
                | CodexErrorDetails::InferenceHookDenied { .. }
        )
        || error.to_codex_protocol_error().is_usage_limit()
}

pub(crate) struct ResponsesStreamRetryState {
    request_id: String,
    recovery_started_at: Option<Instant>,
    retries: u64,
    connection_retries: u64,
    connection_retry_delay: Duration,
}

impl Default for ResponsesStreamRetryState {
    fn default() -> Self {
        Self {
            request_id: uuid::Uuid::new_v4().to_string(),
            recovery_started_at: None,
            retries: 0,
            connection_retries: 0,
            connection_retry_delay: INITIAL_CONNECTION_RETRY_DELAY,
        }
    }
}

impl ResponsesStreamRetryState {
    /// 展示时刻从同一单调时钟快照投影；客户端时钟不会影响引擎退避和预算。
    fn recovery_status(
        &self,
        attempt: u64,
        max_attempts: Option<u64>,
        retry_at: Instant,
        deadline: Instant,
        reason: &str,
    ) -> codex_protocol::stream_recovery::StreamRecovery {
        let now = Instant::now();
        let wall = chrono::Utc::now().timestamp_millis();
        codex_protocol::stream_recovery::StreamRecovery {
            request_id: self.request_id.clone(),
            attempt,
            max_attempts,
            retry_at_ms: wall + retry_at.saturating_duration_since(now).as_millis() as i64,
            budget_deadline_ms: wall + deadline.saturating_duration_since(now).as_millis() as i64,
            reason: reason.to_string(),
            can_retry_now: None,
            extra: Default::default(),
        }
    }

    /// 自动重试同时遵守连接退避和服务端建议；通知交付耗时算入同一个绝对期限。
    fn connection_retry_at(&self, now: Instant, advice: Option<RetryAfter>) -> Instant {
        let local = now + self.connection_retry_delay;
        advice
            .map(RetryAfter::deadline)
            .map_or(local, |remote| remote.max(local))
    }

    /// 单次请求恢复的时限由首次失败固定；提前唤醒和传输切换都不能重置预算。
    fn recovery_deadline(
        &mut self,
        delay: Duration,
        retry_after: Option<RetryAfter>,
    ) -> Option<Instant> {
        let now = Instant::now();
        let started = *self.recovery_started_at.get_or_insert(now);
        let deadline = started + MAX_RECOVERY_WAIT;
        let retry_at = retry_after.map(RetryAfter::deadline).unwrap_or(now + delay);
        (now < deadline && retry_at < deadline).then_some(deadline)
    }
}

/// Server retry advice retained after stream retries are exhausted. The turn ID
/// prevents a reused Guardian session from applying advice from an earlier review.
pub(crate) struct ExhaustedResponseRetry {
    pub(crate) turn_id: String,
    pub(crate) retry_at: Option<tokio::time::Instant>,
}

/// Returns `Ok(())` when the caller should retry the request loop, or the original error when
/// it is terminal or the retry budget is exhausted.
#[tracing::instrument(level = "trace", skip_all, fields(request = ?request))]
pub(crate) async fn handle_response_stream_error(
    retry_state: &mut ResponsesStreamRetryState,
    err: CodexErr,
    client_session: &mut ModelClientSession,
    sess: &Session,
    step_context: &StepContext,
    request: ResponsesStreamRequest,
) -> Result<(), CodexErr> {
    handle_response_stream_error_with_watchdog(
        retry_state,
        err,
        client_session,
        sess,
        step_context,
        request,
        None,
    )
    .await
}

pub(crate) async fn handle_response_stream_error_with_watchdog(
    retry_state: &mut ResponsesStreamRetryState,
    err: CodexErr,
    client_session: &mut ModelClientSession,
    sess: &Session,
    step_context: &StepContext,
    request: ResponsesStreamRequest,
    watchdog: Option<&CompactionWatchdog>,
) -> Result<(), CodexErr> {
    let turn_context = &step_context.turn;
    if matches!(request, ResponsesStreamRequest::Sampling)
        && matches!(err.details(), CodexErrorDetails::ContentFilter)
    {
        record_content_filter_guidance(sess, step_context).await;
    }
    let (operation, phase) = match request {
        ResponsesStreamRequest::Sampling => (RetryOperation::Sampling, None),
        ResponsesStreamRequest::LocalCompaction(phase) => {
            (RetryOperation::LocalCompaction, Some(phase))
        }
        ResponsesStreamRequest::RemoteCompactionV2(phase) => {
            (RetryOperation::RemoteCompactionV2, Some(phase))
        }
    };
    let retry_count = retry_state.retries.saturating_add(1);
    let Some(delay) = err.retry_delay(retry_count) else {
        return Err(err);
    };
    let retry_after = err.retry_after();
    let Some(deadline) = retry_state.recovery_deadline(delay, retry_after) else {
        warn!(
            code = "stream.recovery_budget_exhausted",
            "response recovery budget exhausted"
        );
        record_exhausted_retry(sess, turn_context, retry_after);
        return Err(err);
    };

    let post_turn = matches!(phase, Some(CompactionPhase::PostTurn));
    if turn_context
        .config
        .features
        .enabled(Feature::UnboundedConnectionRetries)
        && !post_turn
        && matches!(err.details(), CodexErrorDetails::ConnectionFailed(_))
        && !turn_context.session_source.is_internal()
        && !turn_context.provider.info().is_amazon_bedrock()
    {
        return retry_connection(
            retry_state,
            sess,
            turn_context,
            err,
            deadline,
            operation,
            watchdog,
        )
        .await;
    }

    let mut max_retries = turn_context.provider.info().stream_max_retries();
    if matches!(request, ResponsesStreamRequest::Sampling) {
        max_retries = crate::session::turn::sampling_stream_max_retries_for_model(
            &step_context.settings.model_info.slug,
            max_retries,
        );
    }
    if post_turn && matches!(request, ResponsesStreamRequest::RemoteCompactionV2(_)) {
        max_retries = max_retries.min(MAX_POST_TURN_REMOTE_COMPACTION_RETRIES);
    }
    let requires_http_fallback = err.requires_http_fallback();
    if requires_http_fallback || retry_state.retries >= max_retries {
        // Match open_model_response: sampling uses the captured step, while
        // both compaction paths use the initial turn model. An HTTP-only model
        // must not consume a fallback attempt or disable sockets for later GPT turns.
        let model = match request {
            ResponsesStreamRequest::Sampling => &step_context.settings.model_info.slug,
            ResponsesStreamRequest::LocalCompaction(_)
            | ResponsesStreamRequest::RemoteCompactionV2(_) => &turn_context.model_info().slug,
        };
        if !requires_http_fallback && !client_session.responses_websocket_enabled_for_model(model) {
            record_exhausted_retry(sess, turn_context, retry_after);
            return Err(err);
        }
        let retry_at = retry_after.map_or_else(Instant::now, RetryAfter::deadline);
        return wait_to_retry(watchdog, retry_at, async {
            let switched =
                client_session.try_switch_fallback_transport(&turn_context.session_telemetry, &err);
            // Another request may already have switched the session to HTTP.
            if switched || requires_http_fallback {
                retry_after_transport_switch(
                    retry_state,
                    sess,
                    turn_context,
                    err,
                    retry_after,
                    deadline,
                )
                .await
            } else {
                record_exhausted_retry(sess, turn_context, retry_after);
                Err(err)
            }
        })
        .await;
    }

    {
        retry_state.retries = retry_count;
        log_retry(request, turn_context, &err, retry_count, max_retries, delay);

        // One clock sample keeps retry telemetry and the absolute deadline consistent.
        let now = Instant::now();
        let retry_at = retry_after.map(RetryAfter::deadline).unwrap_or(now + delay);
        let retry_delay = retry_at.saturating_duration_since(now);
        let reason = recovery_reason(&err);
        let mut recovery =
            retry_state.recovery_status(retry_count, Some(max_retries), retry_at, deadline, reason);
        // 确认预算后、通知之前登记。唯一的等待同时接收自动到期和手动唤醒。
        wait_to_retry(watchdog, retry_at, async {
            let wait = sess
                .retry_waits
                .register(&turn_context.sub_id, &mut recovery, retry_at);
            let network = crate::desktop_wake::NetworkWait::capture();
            let message = format!("Reconnecting... {retry_count}/{max_retries}");
            sess.notify_stream_error(turn_context, message, &err, Some(recovery))
                .await;
            codex_client::record_retry!(retry_count, retry_delay, operation);
            network
                .wait(eligible_for_desktop_wake(&err), wait.wait())
                .await;
            admit_retry_after_wait(sess, turn_context, err, retry_after, deadline)
        })
        .await
    }
}

/// 系统唤醒只能缩短明确的本地传输退避，展示原因也可能包含提供方错误。
fn eligible_for_desktop_wake(err: &CodexErr) -> bool {
    matches!(
        err.details(),
        CodexErrorDetails::ConnectionFailed(_) | CodexErrorDetails::ResponseStreamFailed(_)
    ) && err.retry_after().is_none()
        && err.http_status_code_value().is_none()
}

/// 优先保留容量这一业务原因，网关状态和连接失败独立展示。
fn recovery_reason(err: &CodexErr) -> &'static str {
    match err.details() {
        CodexErrorDetails::ServerOverloaded | CodexErrorDetails::PolicyCapacityUnavailable => {
            "capacity"
        }
        CodexErrorDetails::RateLimitExceeded(_) => "rate_limit",
        CodexErrorDetails::Timeout | CodexErrorDetails::RequestTimeout => "timeout",
        _ => match err.http_status_code_value() {
            Some(429) => "rate_limit",
            Some(408) => "timeout",
            Some(502 | 503 | 504) => "gateway",
            _ => "connection",
        },
    }
}

/// Local compaction reserves a full idle window for the next attempt and
/// counts notification delivery and backoff toward that same reservation.
async fn wait_to_retry(
    watchdog: Option<&CompactionWatchdog>,
    retry_at: Instant,
    wait: impl Future<Output = Result<(), CodexErr>>,
) -> Result<(), CodexErr> {
    if let Some(watchdog) = watchdog {
        watchdog.admit_retry(retry_at.saturating_duration_since(Instant::now()))?;
        watchdog.wait("retry_backoff", wait).await??;
        watchdog.admit_retry(Duration::ZERO)?;
    } else {
        wait.await?;
    }
    Ok(())
}

/// 切换仅更换传输，不重新分配次数或时间预算。
async fn retry_after_transport_switch(
    retry_state: &ResponsesStreamRetryState,
    sess: &Session,
    turn_context: &TurnContext,
    err: CodexErr,
    retry_after: Option<RetryAfter>,
    deadline: Instant,
) -> Result<(), CodexErr> {
    // 切换传输仍属于恢复，必须通知状态栏；累计次数与时间预算不能重置。
    let error_kind: &'static str = CodexErrKind::from(&err).into();
    warn!(
        turn_id = %turn_context.sub_id,
        error_kind,
        http_status_code = err.http_status_code_value(),
        "Falling back from WebSockets to HTTPS transport"
    );
    let retry_at = retry_after.map_or_else(Instant::now, RetryAfter::deadline);
    let mut recovery = retry_state.recovery_status(
        retry_state.retries.saturating_add(1),
        None,
        retry_at,
        deadline,
        "transport",
    );
    // 传输切换不消耗常规尝试次数，隔离等待身份以免迟到的点击唤醒下一次重试。
    recovery.request_id.push_str("-transport");
    let wait = retry_after.map(|_| {
        sess.retry_waits
            .register(&turn_context.sub_id, &mut recovery, retry_at)
    });
    sess.notify_stream_error(
        turn_context,
        "Reconnecting... switching transport",
        &err,
        Some(recovery),
    )
    .await;
    if let Some(wait) = wait {
        wait.wait().await;
    }
    admit_retry_after_wait(sess, turn_context, err, retry_after, deadline)
}

/// 连接恢复只受既定时间预算约束，通知和等待共用同一绝对重试时刻。
async fn retry_connection(
    retry_state: &mut ResponsesStreamRetryState,
    sess: &Session,
    turn_context: &TurnContext,
    err: CodexErr,
    deadline: Instant,
    operation: RetryOperation,
    watchdog: Option<&CompactionWatchdog>,
) -> Result<(), CodexErr> {
    let retry_after = err.retry_after();
    let now = Instant::now();
    let retry_at = retry_state.connection_retry_at(now, retry_after);
    let retry_delay = retry_at.saturating_duration_since(now);
    if retry_at >= deadline {
        record_exhausted_retry(sess, turn_context, retry_after);
        return Err(err);
    }
    wait_to_retry(watchdog, retry_at, async {
        let error_kind: &'static str = CodexErrKind::from(&err).into();
        warn!(
            turn_id = %turn_context.sub_id,
            error_kind,
            http_status_code = err.http_status_code_value(),
            ?retry_delay,
            "stream connection failed; waiting to retry"
        );
        let mut recovery = retry_state.recovery_status(
            retry_state.connection_retries.saturating_add(1),
            None,
            retry_at,
            deadline,
            recovery_reason(&err),
        );
        // 连接与普通重试分别计数，隔离标识以免同一次采样的两个第 1 次互相唤醒。
        recovery.request_id.push_str("-connection");
        let wait = sess
            .retry_waits
            .register(&turn_context.sub_id, &mut recovery, retry_at);
        let network = crate::desktop_wake::NetworkWait::capture();
        sess.notify_stream_error(
            turn_context,
            "Reconnecting... waiting for network",
            &err,
            Some(recovery),
        )
        .await;
        retry_state.connection_retries = retry_state.connection_retries.saturating_add(1);
        codex_client::record_retry!(retry_state.connection_retries, retry_delay, operation);
        network
            .wait(eligible_for_desktop_wake(&err), wait.wait())
            .await;
        retry_state.connection_retry_delay = retry_state
            .connection_retry_delay
            .saturating_mul(2)
            .min(MAX_CONNECTION_RETRY_DELAY);
        admit_retry_after_wait(sess, turn_context, err, retry_after, deadline)
    })
    .await
}

/// 通知交付、休眠和调度延迟均计入原预算；返回成功才允许调用者发出下一请求。
fn admit_retry_after_wait(
    sess: &Session,
    turn: &TurnContext,
    err: CodexErr,
    advice: Option<RetryAfter>,
    deadline: Instant,
) -> Result<(), CodexErr> {
    if Instant::now() >= deadline {
        warn!(
            code = "stream.recovery_budget_exhausted",
            "response recovery budget exhausted after waiting"
        );
        record_exhausted_retry(sess, turn, advice);
        return Err(err);
    }
    Ok(())
}

/// 所有预算耗尽路径都保留服务端建议，避免上层恢复提前重发。
fn record_exhausted_retry(sess: &Session, turn: &TurnContext, advice: Option<RetryAfter>) {
    sess.services
        .thread_extension_data
        .insert(ExhaustedResponseRetry {
            turn_id: turn.sub_id.clone(),
            retry_at: advice.map(RetryAfter::deadline),
        });
}

/// 内容过滤的上下文提示属于历史写入，在重试判定之前保持既有顺序。
async fn record_content_filter_guidance(sess: &Session, step_context: &StepContext) {
    let model_info = &step_context.settings.model_info;
    let guidance = ContentFilterGuidance {
        text: codex_prompts::ResolvedModelMessages::from_model(model_info)
            .content_filter_guidance()
            .to_string(),
    };
    sess.record_conversation_items(
        &step_context.turn,
        model_info,
        &[ContextualUserFragment::into(guidance)],
    )
    .await;
}

fn log_retry(
    request: ResponsesStreamRequest,
    turn_context: &TurnContext,
    err: &CodexErr,
    retries: u64,
    max_retries: u64,
    delay: Duration,
) {
    let error_kind: &'static str = CodexErrKind::from(err).into();
    warn!(
        turn_id = %turn_context.sub_id,
        ?request,
        retries,
        max_retries,
        ?delay,
        error_kind,
        http_status_code = err.http_status_code_value(),
        "retrying response stream"
    );
}

#[cfg(test)]
#[path = "responses_retry_tests.rs"]
mod tests;
