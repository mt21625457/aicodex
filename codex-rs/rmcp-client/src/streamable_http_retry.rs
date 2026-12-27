use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;
use std::time::Instant;

use anyhow::Result;
use anyhow::anyhow;
use codex_exec_server::ExecServerError;
use codex_http_client::RetryAfter;
use futures::future::BoxFuture;
use rmcp::service::ClientInitializeError;
use rmcp::service::ServiceError;
use rmcp::transport::streamable_http_client::StreamableHttpError;
use tokio::time;
use tracing::warn;

use crate::http_client_adapter::HttpHandshake;
use crate::http_client_adapter::StreamableHttpClientAdapterError;

use super::ClientOperationError;
use super::InitializeContext;
use super::InitializeMode;
use super::PendingTransport;
use super::ReadySession;
use super::RmcpClient;
use super::TransportRecipe;

const JSON_RPC_INTERNAL_ERROR_CODE: i64 = -32603;
pub(super) const STREAMABLE_HTTP_RETRY_DELAYS_MS: [u64; 2] = [250, 1_000];

// One handshake can span multiple transports. Forget its negotiation state on
// completion or cancellation so session recovery starts with a fresh budget.
struct HttpHandshakeGuard<'a>(&'a Mutex<HttpHandshake>);

impl Drop for HttpHandshakeGuard<'_> {
    fn drop(&mut self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = HttpHandshake::default();
    }
}

impl RmcpClient {
    // Box the entire retry loop once so startup and recovery share the handshake code.
    pub(super) fn connect_pending_transport_with_initialize_retries<'a>(
        &'a self,
        initial_transport: PendingTransport,
        initialize_context: &'a InitializeContext,
        mode: InitializeMode,
    ) -> BoxFuture<'a, Result<Arc<ReadySession>>> {
        Box::pin(self.connect_with_retries(
            initial_transport,
            initialize_context,
            mode,
            &STREAMABLE_HTTP_RETRY_DELAYS_MS,
        ))
    }

    async fn connect_with_retries(
        &self,
        initial_transport: PendingTransport,
        initialize_context: &InitializeContext,
        mode: InitializeMode,
        retry_delays_ms: &[u64],
    ) -> Result<Arc<ReadySession>> {
        let timeout = initialize_context.timeout;
        let handshake = match &self.transport_recipe {
            TransportRecipe::StreamableHttp { handshake, .. } => {
                Some(HttpHandshakeGuard(handshake))
            }
            TransportRecipe::InProcess { .. }
            | TransportRecipe::ParentSocket(_)
            | TransportRecipe::Stdio { .. } => None,
        };
        let mut retry_deadline = timeout.map(|duration| Instant::now() + duration);
        let mut transport = initial_transport;
        let mut retries = retry_delays_ms.iter().copied().enumerate();

        loop {
            let retry = retries.next();
            if let PendingTransport::StreamableHttpWithOAuth { oauth_runtime, .. } = &transport {
                // OAuth refresh has its own lock and provider request bounds. Exclude it from the
                // MCP handshake budget, and finish persistence before attempting initialize.
                let refresh_started_at = Instant::now();
                oauth_runtime.refresh_if_needed().await?;
                if let Some(deadline) = retry_deadline.as_mut() {
                    *deadline += refresh_started_at.elapsed();
                }
            }
            let mut attempt_timeout = remaining_initialize_timeout(timeout, retry_deadline)?;
            if let InitializeMode::ExpiredReplyRecovery(Some(deadline)) = mode {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(initialize_timeout_error(timeout, remaining));
                }
                attempt_timeout =
                    Some(attempt_timeout.map_or(remaining, |init| init.min(remaining)));
            }

            if let Some(handshake) = &handshake {
                let mut state = handshake.0.lock().unwrap_or_else(PoisonError::into_inner);
                state.deadline =
                    attempt_timeout.and_then(|duration| Instant::now().checked_add(duration));
                state.final_attempt = retry.is_none();
                state.last_rejection = None;
            }
            let error = match self
                .connect_pending_transport(transport, initialize_context, attempt_timeout)
                .await
            {
                Ok(result) => return Ok(result),
                Err(error) => error,
            };
            let Some((attempt, delay_ms)) = retry else {
                return Err(error);
            };
            let TransportRecipe::StreamableHttp { server_name, .. } = &self.transport_recipe else {
                return Err(error);
            };
            let Some(operation) = Self::retryable_initialize_operation(&error) else {
                return Err(error);
            };
            let deadline = match mode {
                InitializeMode::ExpiredReplyRecovery(Some(end)) => {
                    Some(retry_deadline.map_or(end, |local| local.min(end)))
                }
                _ => retry_deadline,
            };
            let Some(delay) =
                startup_retry_delay(delay_ms, Self::startup_retry_after(&error), deadline)
            else {
                return Err(error);
            };

            // 传输错误可带完整 URL、响应正文或动态凭据。保留服务器和失败阶段，不展开错误链。
            warn!(
                ?server_name,
                operation,
                http_status = ?crate::startup_http_status(&error),
                attempt = attempt + 1,
                max_attempts = retry_delays_ms.len() + 1,
                delay_ms = delay.as_millis(),
                "streamable HTTP MCP initialize failed with a retryable error; retrying"
            );
            if !sleep_with_retry_deadline(delay, deadline).await {
                return Err(initialize_timeout_error(timeout, delay));
            }
            let pending = Self::pending_transport_for(&self.transport_recipe, mode);
            transport = match remaining_initialize_timeout(timeout, retry_deadline)? {
                Some(remaining) => time::timeout(remaining, pending)
                    .await
                    .map_err(|_| initialize_timeout_error(timeout, remaining))??,
                None => pending.await?,
            };
        }
    }

    /// Keep the original server deadline across startup and later reconnects.
    pub fn startup_retry_after(error: &anyhow::Error) -> Option<RetryAfter> {
        error.chain().find_map(|source| {
            if let Some(error) = source.downcast_ref::<HandshakeError>() {
                return error.retry_after;
            }
            source.downcast_ref::<ClientOperationError>()?.retry_after()
        })
    }

    /// Only retry explicit transient rejections before a session was established.
    pub fn is_transient_http_initialize_error(error: &anyhow::Error) -> bool {
        error.downcast_ref::<HandshakeError>().is_some_and(|error| {
            matches!(error.status, Some(408 | 429 | 500 | 502 | 503 | 504))
                && matches!(
                    handshake_http_error(&error.source),
                    Some(("send initialize request" | "send discover request", _))
                )
        })
    }

    /// 只返回允许重试的握手阶段。回退后的失败仍由最后一次协议协商决定。
    fn retryable_initialize_operation(error: &anyhow::Error) -> Option<&'static str> {
        error.chain().find_map(|source| {
            let initialize = source
                .downcast_ref::<HandshakeError>()
                .map(|error| &error.source)
                .or_else(|| source.downcast_ref::<ClientInitializeError>())?;
            let (context, transport) = handshake_http_error(initialize)?;
            let retryable = Self::is_retryable_streamable_http_error(transport);
            match context {
                "send initialize request" if retryable => Some("initialize"),
                "send discover request" if retryable => Some("server/discover"),
                "send initialized notification"
                    if retryable
                        || matches!(transport, StreamableHttpError::TransportChannelClosed) =>
                {
                    Some("notifications/initialized")
                }
                _ => None,
            }
        })
    }

    pub(crate) fn task_poll_retry_delay(
        error: &ClientOperationError,
        attempt: usize,
    ) -> Option<Duration> {
        let delay = Duration::from_millis(*STREAMABLE_HTTP_RETRY_DELAYS_MS.get(attempt)?);
        let ClientOperationError::Service(ServiceError::TransportSend(transport)) = error else {
            return None;
        };
        let error = transport.error.downcast_ref()?;
        if !Self::is_retryable_streamable_http_error(error) {
            return None;
        }
        if let Some(hint) = http_retry_after(error) {
            return Some(delay.max(hint.remaining_delay()));
        }
        Some(delay)
    }

    pub(super) fn is_retryable_streamable_http_error(
        error: &StreamableHttpError<StreamableHttpClientAdapterError>,
    ) -> bool {
        match error {
            StreamableHttpError::Client(StreamableHttpClientAdapterError::Auth(
                codex_api::AuthError::Transient(_),
            )) => true,
            StreamableHttpError::Client(
                StreamableHttpClientAdapterError::HttpRequest(error)
                | StreamableHttpClientAdapterError::HandshakeHttpRequest(error),
            ) => match error {
                ExecServerError::HttpRequest(_) => true,
                ExecServerError::Server { code, message } => {
                    *code == JSON_RPC_INTERNAL_ERROR_CODE
                        && message.starts_with("http/request failed:")
                }
                ExecServerError::Protocol(message) => {
                    message.starts_with("http response stream `") && message.contains("` failed:")
                }
                _ => false,
            },
            StreamableHttpError::Client(StreamableHttpClientAdapterError::HttpStatus {
                retryable,
                ..
            }) => *retryable,
            StreamableHttpError::AuthRequired(_)
            | StreamableHttpError::InsufficientScope(_)
            | StreamableHttpError::SessionExpired
            | StreamableHttpError::UnexpectedContentType(_)
            | StreamableHttpError::ServerDoesNotSupportSse
            | StreamableHttpError::Deserialize(_)
            | StreamableHttpError::Client(StreamableHttpClientAdapterError::Auth(
                codex_api::AuthError::Build(_),
            ))
            | StreamableHttpError::Client(StreamableHttpClientAdapterError::SessionExpired404)
            | StreamableHttpError::Client(StreamableHttpClientAdapterError::Header(_)) => false,
            _ => false,
        }
    }
}

impl ClientOperationError {
    pub(super) fn retry_after(&self) -> Option<RetryAfter> {
        let Self::Service(ServiceError::TransportSend(transport)) = self else {
            return None;
        };
        http_retry_after(transport.error.downcast_ref()?)
    }
}

fn http_retry_after(
    error: &StreamableHttpError<StreamableHttpClientAdapterError>,
) -> Option<RetryAfter> {
    match error {
        StreamableHttpError::Client(StreamableHttpClientAdapterError::HttpStatus {
            retry_after,
            ..
        }) => *retry_after,
        _ => None,
    }
}

// If the server asks us to wait beyond this startup, preserve the rejection
// and its deadline for the next turn instead of converting it to a timeout.
pub(super) fn startup_retry_delay(
    local_ms: u64,
    hint: Option<RetryAfter>,
    deadline: Option<Instant>,
) -> Option<Duration> {
    let local = Duration::from_millis(local_ms);
    let Some(hint) = hint else {
        return Some(local);
    };
    let delay = local.max(hint.remaining_delay());
    deadline
        .is_none_or(|end| delay < end.saturating_duration_since(Instant::now()))
        .then_some(delay)
}

// After fallback the initialize failure determines whether to retry.
fn handshake_http_error(
    mut error: &ClientInitializeError,
) -> Option<(&str, &StreamableHttpError<StreamableHttpClientAdapterError>)> {
    while let ClientInitializeError::LegacyFallbackFailed { fallback, .. } = error {
        error = fallback;
    }
    let ClientInitializeError::TransportError { error, context } = error else {
        return None;
    };
    Some((context, error.error.downcast_ref()?))
}

fn remaining_initialize_timeout(
    timeout: Option<Duration>,
    deadline: Option<Instant>,
) -> Result<Option<Duration>> {
    let Some(deadline) = deadline else {
        return Ok(None);
    };
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        Err(initialize_timeout_error(timeout, remaining))
    } else {
        Ok(Some(remaining))
    }
}

fn initialize_timeout_error(timeout: Option<Duration>, fallback: Duration) -> anyhow::Error {
    let duration = timeout.unwrap_or(fallback);
    anyhow!("timed out handshaking with MCP server after {duration:?}")
}

pub(super) async fn sleep_with_retry_deadline(delay: Duration, deadline: Option<Instant>) -> bool {
    if let Some(deadline) = deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        time::timeout(remaining, time::sleep(delay)).await.is_ok()
    } else {
        time::sleep(delay).await;
        true
    }
}

#[derive(Debug, thiserror::Error)]
#[error("handshaking with MCP server failed: {source}")]
pub(crate) struct HandshakeError {
    #[source]
    pub(super) source: ClientInitializeError,
    pub(crate) status: Option<u16>,
    pub(super) retry_after: Option<RetryAfter>,
}

#[cfg(test)]
#[path = "streamable_http_retry_tests.rs"]
mod tests;
