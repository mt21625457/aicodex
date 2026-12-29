use crate::session::step_context::StepContext;
use codex_analytics::CompactionImplementation;
use codex_analytics::CompactionReason;
use codex_otel::SessionTelemetry;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::CodexErrorSubreason;
use tracing::warn;

/// 只认可打开 Responses 请求时的结构化上游余额拒绝。402 也用于组织预算、
/// 权限和套餐限制；这些错误、网关本地拒绝和禁止重试信号均不允许换模型。
pub(crate) fn is_insufficient_balance(error: &CodexErr) -> bool {
    let CodexErrorDetails::UnexpectedStatus(response) = error.details() else {
        return false;
    };
    if error.retry_disabled()
        || response.status != http::StatusCode::PAYMENT_REQUIRED
        || response.identity_authorization_error.is_some()
        || response.identity_error_code.is_some()
    {
        return false;
    }
    let Ok(body) = serde_json::from_str::<serde_json::Value>(&response.body) else {
        return false;
    };
    let refusal = &body["error"];
    // API bridge 也会读取 detail.code，且部分额度和授权分类仅适用于 429/403。
    // 402 中出现矛盾的结构化拒绝时保留原错误。直连端点可省略 type 或使用通用类型。
    if refusal["code"] != "insufficient_balance_error"
        || body
            .pointer("/detail/code")
            .is_some_and(|code| code != &refusal["code"])
        || matches!(
            refusal["type"].as_str(),
            Some(
                "usage_limit_reached"
                    | "permission_error"
                    | "authentication_error"
                    | "gateway_error"
            )
        )
    {
        return false;
    }
    // 直连兼容端点可省略诊断。若网关提供了诊断，其归属和状态必须与上游拒绝一致。
    let Some(diagnostic) = refusal.get("diagnostic") else {
        return true;
    };
    diagnostic.is_object()
        && diagnostic
            .get("source")
            .is_none_or(|source| source == "upstream")
        && diagnostic
            .get("stage")
            .is_none_or(|stage| stage == "upstream_response" || stage == "provider_response")
        && diagnostic
            .get("upstream_attempted")
            .is_none_or(|value| value == true)
        && diagnostic
            .get("upstream_status")
            .is_none_or(|value| value == 402)
}

/// Returns whether a failed compaction attempt should use the current model.
pub(crate) fn should_retry_with_current_model(
    error: &CodexErr,
    previous: &StepContext,
    current: &StepContext,
) -> bool {
    // Older endpoints reject compaction on a retired model with a message-only
    // HTTP 400. Allow the single switch to the user's current model, never a
    // transport retry, a structured invalid request, or an in-stream error.
    let model_changed = previous.settings.model_info.slug != current.settings.model_info.slug;
    let legacy_rejection = model_changed
        && matches!(error.details(), CodexErrorDetails::InvalidRequest(_))
        && error.subreason() == Some(CodexErrorSubreason::LegacyHttpMessage);
    if error.retry_disabled()
        || (crate::responses_retry::is_terminal_sampling_outcome(error) && !legacy_rejection)
        || matches!(
            error.details(),
            CodexErrorDetails::TurnAborted
                | CodexErrorDetails::Interrupted
                | CodexErrorDetails::WorkspaceAccessDenied(_)
                | CodexErrorDetails::ContentPolicyViolation { .. }
        )
        || (!model_changed
            && previous.turn.cyber_access_program == current.turn.cyber_access_program)
    {
        return false;
    }

    current.turn.provider.info().is_openai()
        && current
            .turn
            .auth_manager
            .as_deref()
            .and_then(codex_login::AuthManager::auth_cached)
            .is_some_and(|auth| auth.uses_codex_backend() || auth.is_api_key_auth())
}

pub(crate) fn record_model_fallback(
    session_telemetry: &SessionTelemetry,
    previous_model: &str,
    current_model: &str,
    reason: CompactionReason,
    implementation: CompactionImplementation,
    fallback_error: Option<&CodexErr>,
) {
    let reason_tag = match reason {
        CompactionReason::UserRequested => "user_requested",
        CompactionReason::ContextLimit => "context_limit",
        CompactionReason::ModelDownshift => "model_downshift",
        CompactionReason::CompHashChanged => "comp_hash_changed",
    };
    let implementation_tag = match implementation {
        CompactionImplementation::Responses => "responses",
        CompactionImplementation::ResponsesCompactionV2 => "responses_compaction_v2",
    };
    let outcome = if fallback_error.is_none() {
        "succeeded"
    } else {
        "failed"
    };
    session_telemetry.counter(
        "codex.compaction.model_fallback",
        /*inc*/ 1,
        &[
            ("reason", reason_tag),
            ("implementation", implementation_tag),
            ("outcome", outcome),
        ],
    );
    warn!(
        previous_model,
        current_model,
        ?reason,
        ?implementation,
        outcome,
        // 失败体可能包含上游回显或凭据；仅记录状态，不写入错误原文。
        http_status = fallback_error.and_then(CodexErr::http_status_code_value),
        "previous-model compaction failed; retried with current model"
    );
}
