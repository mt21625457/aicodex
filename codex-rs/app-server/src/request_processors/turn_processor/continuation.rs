//! 用户主动续做只引用原回合，输入、权限与配置均不能通过此请求覆盖。
//! 上一轮是否确实仍可续做，由 Core 在占用空闲执行槽时一并判断。

use super::*;
use codex_app_server_protocol::TurnContinueParams;
use codex_app_server_protocol::TurnContinueResponse;

impl TurnRequestProcessor {
    /// 先核对提供方和连接生命周期，再将空输入交给 Core。断开的连接不创建无人接收的新回合。
    pub(crate) async fn turn_continue(
        &self,
        request_id: &ConnectionRequestId,
        params: TurnContinueParams,
        client_name: Option<String>,
        client_version: Option<String>,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.continue_interrupted_turn(request_id, params, client_name, client_version)
            .await
            .inspect_err(|error| {
                self.track_error_response(request_id, error, /*error_type*/ None);
            })
    }

    async fn continue_interrupted_turn(
        &self,
        request_id: &ConnectionRequestId,
        params: TurnContinueParams,
        client_name: Option<String>,
        client_version: Option<String>,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        if params.expected_previous_turn_id.trim().is_empty() {
            return Err(invalid_params("expectedPreviousTurnId must not be empty"));
        }
        let Some((_, thread)) = self
            .load_thread_with_listener(request_id, &params.thread_id)
            .await?
        else {
            return Ok(None);
        };
        self.config_manager
            .check_thread_model_provider(thread.provider_config().await.as_ref())
            .await
            .map_err(|error| config_load_error(&error))?;
        Self::set_app_server_client_info(thread.as_ref(), client_name, client_version).await?;
        let submission = thread
            .continue_interrupted_turn_if_idle(
                params.expected_previous_turn_id,
                self.request_trace_context(request_id).await,
            )
            .await
            .map_err(|err| match err.details() {
                CodexErrorDetails::InvalidRequest(message) => invalid_request(message.clone()),
                _ => internal_error(format!("failed to continue interrupted turn: {err}")),
            })?;
        match submission {
            TurnInputSubmission::Started {
                turn_id,
                root_turn_id,
            } => {
                let turn = self
                    .record_accepted_turn(request_id, turn_id, root_turn_id)
                    .await;
                Ok(Some(TurnContinueResponse { turn }.into()))
            }
            TurnInputSubmission::NotSubmitted { reason } => Err(continuation_rejection(reason)),
            TurnInputSubmission::Accepted | TurnInputSubmission::Steered { .. } => Err(
                internal_error("continuation unexpectedly joined an existing turn"),
            ),
        }
    }
}

/// 客户端可按 reason 刷新线程，不能在拒绝后重试为普通消息或无条件启动。
fn continuation_rejection(reason: NotSubmittedReason) -> JSONRPCErrorError {
    let (reason, message) = match reason {
        NotSubmittedReason::ServerDraining => return crate::error_code::server_draining_error(),
        NotSubmittedReason::Superseded => (
            "turnNotContinuable",
            "expected turn is not the latest interrupted turn",
        ),
        NotSubmittedReason::NotIdle | NotSubmittedReason::PendingTriggerTurn => {
            ("threadBusy", "thread already has an active or pending turn")
        }
        other => return internal_error(format!("unexpected continuation rejection: {other:?}")),
    };
    let mut error = invalid_request(message);
    error.data = Some(serde_json::json!({ "reason": reason }));
    error
}
