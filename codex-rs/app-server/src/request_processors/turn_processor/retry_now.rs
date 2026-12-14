//! 只唤醒已加载线程中由内核持有的等待，禁止通过新建轮次或输入队列模拟重试。

use super::ClientResponsePayload;
use super::JSONRPCErrorError;
use super::TurnRequestProcessor;
use super::invalid_request;
use codex_app_server_protocol::TurnRetryNowParams;
use codex_app_server_protocol::TurnRetryNowResponse;
use codex_app_server_protocol::TurnRetryNowStatus;
use codex_core::RetryNowStatus;

impl TurnRequestProcessor {
    /// 同线程请求按序派发。旧卡片和停止、自动唤醒之间的竞争由内核同步裁决。
    pub(crate) async fn turn_retry_now(
        &self,
        params: TurnRetryNowParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        if params.turn_id.trim().is_empty()
            || params.request_id.trim().is_empty()
            || params.attempt == 0
        {
            return Err(invalid_request("invalid retry target"));
        }
        let (thread_id, thread) = self.load_thread(&params.thread_id).await?;
        let Some(state) = self
            .thread_state_manager
            .thread_state_if_present(thread_id)
            .await
        else {
            return Ok(Some(
                TurnRetryNowResponse {
                    status: TurnRetryNowStatus::Stale,
                }
                .into(),
            ));
        };
        let mut state = state.lock().await;
        // 停止请求先到时，即使内核尚未收到中断信号，旧卡片也不能抢先唤醒。
        // 在监听器锁下原子检查运行时替换和中断登记，持锁期间只做同步操作。
        let status = if state.listener_shutdown
            || !state.listener_matches(&thread)
            || state.active_turn_id() != Some(params.turn_id.as_str())
            || state
                .pending_interrupts
                .iter()
                .any(|(id, _)| id == &params.turn_id)
        {
            TurnRetryNowStatus::Stale
        } else {
            match thread.retry_now(&params.turn_id, &params.request_id, params.attempt) {
                RetryNowStatus::Accepted => {
                    state.consume_retry_plan(&params.turn_id, &params.request_id, params.attempt);
                    TurnRetryNowStatus::Accepted
                }
                RetryNowStatus::Stale => TurnRetryNowStatus::Stale,
                RetryNowStatus::Blocked => TurnRetryNowStatus::Blocked,
            }
        };
        Ok(Some(TurnRetryNowResponse { status }.into()))
    }
}
