#![cfg(test)]

use super::PrewarmInput;
use crate::context_manager::ContextManager;
use crate::session::tests::make_session_and_context;
use std::sync::Arc;
use std::task::Poll;

#[tokio::test]
async fn history_prewarm_checks_the_selected_provider_and_model() {
    let (session, _) = make_session_and_context().await;
    let session = Arc::new(session);
    assert!(session.services.model_client.responses_websocket_enabled());

    // The shared provider advertises WebSockets for GPT only.
    {
        let mut state = session.state.lock().await;
        let settings = Arc::make_mut(&mut state.session_configuration.step_settings);
        settings.collaboration_mode.settings.model = "deepseek-chat".to_string();
    }
    session
        .schedule_startup_prewarm(PrewarmInput::History)
        .await;
    assert!(session.state.lock().await.startup_prewarm.is_none());

    // A provider change must not schedule a GPT history upload on the old socket.
    {
        let mut state = session.state.lock().await;
        let configuration = &mut state.session_configuration;
        let settings = Arc::make_mut(&mut configuration.step_settings);
        settings.collaboration_mode.settings.model = "gpt-5.5".to_string();
        let mut provider = configuration.provider.info().clone();
        provider.supports_websockets = false;
        configuration.provider = codex_model_provider::create_model_provider(provider, None);
    }
    session
        .schedule_startup_prewarm(PrewarmInput::History)
        .await;
    assert!(session.state.lock().await.startup_prewarm.is_none());
}

#[tokio::test]
async fn stopping_image_preparation_preserves_the_restore_barrier() {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let mut input = PrewarmInput::Restoring(receiver);
    {
        let image_readiness = input.take_restored_history();
        tokio::pin!(image_readiness);
        assert!(matches!(
            futures::poll!(&mut image_readiness),
            Poll::Pending
        ));
    }
    let frame_readiness = input.take_restored_history();
    tokio::pin!(frame_readiness);
    assert!(matches!(
        futures::poll!(&mut frame_readiness),
        Poll::Pending
    ));
    assert!(sender.send(ContextManager::default()).is_ok());
    assert!(frame_readiness.await.unwrap().is_some());
}
