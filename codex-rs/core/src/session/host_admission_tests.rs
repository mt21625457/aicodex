#![cfg(test)]
//! Prompt submission interrupted during host admission or pre-turn compaction.

use super::*;
use codex_protocol::protocol::HookEventName;
use codex_protocol::protocol::HookExecutionMode;
use pretty_assertions::assert_eq;

async fn session_with_submit_hooks(
    home: &Path,
    async_handlers: &[bool],
) -> anyhow::Result<(
    Arc<Session>,
    Arc<TurnContext>,
    async_channel::Receiver<Event>,
)> {
    let handlers: Vec<_> = async_handlers
        .iter()
        .map(|enabled| json!({"type": "command", "command": "echo {}", "async": enabled}))
        .collect();
    let hooks = json!({"hooks": {"UserPromptSubmit": [{"hooks": handlers}]}});
    std::fs::write(home.join("hooks.json"), hooks.to_string())?;
    Ok(make_session_and_context_with_auth_config_home_and_rx(
        CodexAuth::from_api_key("Test API Key"),
        Vec::new(),
        home,
        |config| {
            config.bypass_hook_trust = true;
            config.features.enable(Feature::CodexHooks).unwrap();
        },
    )
    .await)
}

#[tokio::test]
async fn interrupted_prompt_does_not_schedule_async_submit_hook() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let (mut session, turn, _events) = session_with_submit_hooks(home.path(), &[true]).await?;
    let attempts = gate_host_admission(&mut session);
    session.refresh_hooks(Arc::clone(&turn.config)).await;
    assert_eq!(
        session
            .hooks()
            .execution_mode_for_event(HookEventName::UserPromptSubmit),
        Some(HookExecutionMode::Async),
    );
    let prompt = TurnInputRequest::user_input(vec![ResolvedUserInput::text("Interrupted".into())]);
    crate::session::turn_input::handle(
        &session,
        prompt,
        TurnInputMode::StartOrSteer,
        "test-submission".into(),
    )
    .await?;
    let _pending = timeout(Duration::from_secs(10), attempts.recv()).await??;
    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
    // Async hooks publish their result before leaving the task set.
    assert!(!session.hooks().has_pending_async_tasks());
    assert!(session.async_hook_results.is_empty());
    let history = raw_history_items(&session.clone_history().await);
    assert!(!user_input_texts(&history).contains(&"Interrupted"));
    Ok(())
}

#[test_case::test_case(&[true], HookExecutionMode::Async; "async only")]
#[test_case::test_case(&[false], HookExecutionMode::Sync; "sync only")]
#[test_case::test_case(&[true, false], HookExecutionMode::Sync; "mixed")]
#[tokio::test]
async fn interrupted_controller_prompt_respects_blocking_submit_hooks(
    async_handlers: &[bool],
    expected_mode: HookExecutionMode,
) -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let (session, turn, _events) = session_with_submit_hooks(home.path(), async_handlers).await?;
    session.refresh_hooks(Arc::clone(&turn.config)).await;
    assert_eq!(
        session
            .hooks()
            .execution_mode_for_event(HookEventName::UserPromptSubmit),
        Some(expected_mode),
    );
    turn.park_initial_input(vec![TurnInput::UserInput {
        metadata: Default::default(),
        content: vec![ResolvedUserInput::text("Interrupted".into())],
        client_id: None,
    }]);
    let state = tokio::sync::Mutex::new(crate::state::TurnState::default());
    session
        .record_pending_initial_input(&turn, &state, Some(&TurnAbortReason::Interrupted))
        .await?;
    assert!(!session.hooks().has_pending_async_tasks());
    assert!(session.async_hook_results.is_empty());
    let history = raw_history_items(&session.clone_history().await);
    assert_eq!(
        user_input_texts(&history).contains(&"Interrupted"),
        expected_mode == HookExecutionMode::Async,
    );
    Ok(())
}
