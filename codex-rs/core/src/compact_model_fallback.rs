use crate::session::step_context::StepContext;
use codex_analytics::CompactionImplementation;
use codex_analytics::CompactionReason;
use codex_otel::SessionTelemetry;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::CodexErrorSubreason;
use tracing::warn;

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
        ?fallback_error,
        "previous-model compaction failed; retried with current model"
    );
}
