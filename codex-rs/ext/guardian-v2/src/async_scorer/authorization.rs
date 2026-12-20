//! Uses the host authorization snapshot for asynchronous score freshness.

use std::sync::Arc;

use codex_core::CodexThread;
use codex_protocol::error::Result;

pub(super) use codex_core::GuardianScoreAuthorization as ScoreAuthorization;

pub(super) fn matches_authorization(
    captured: &ScoreAuthorization,
    current: &ScoreAuthorization,
) -> bool {
    (!codex_guardian_reviewer::follow_active_model()
        || captured
            .model
            .as_ref()
            .zip(current.model.as_ref())
            .is_some_and(|(captured, current)| Arc::ptr_eq(captured, current)))
        && captured == current
}

pub(super) async fn is_current(
    captured: &ScoreAuthorization,
    thread: &CodexThread,
) -> Result<bool> {
    ScoreAuthorization::current(thread, &captured.permissions)
        .await
        .map(|current| matches_authorization(captured, &current))
}
