//! HTTP 启动可能比可选工具的等待期限更长。CLI 只提示一次，诊断日志保留最终结果。

use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tracing::info;
use tracing::warn;

use super::StartupOutcomeError;
use crate::mcp::CODEX_APPS_MCP_SERVER_NAME;

/// 多个轮次共享同一启动任务。这个标志只为一次用户提示去重，不负责发布工具目录。
pub(crate) fn report_http_omission(server_name: &str, gate: &AtomicBool) {
    if !gate.swap(true, Ordering::Relaxed) {
        warn!(target: "codex_mcp_startup", ?server_name, reason = "startup still pending; omitted from this turn", "MCP server unavailable");
    }
}

pub(super) fn report_apps_reconnect_failure(error: &StartupOutcomeError, retry_after: Duration) {
    let (http_status, reason) = match error {
        StartupOutcomeError::Failed {
            error,
            http_status,
            is_authentication_required,
            ..
        } => (
            *http_status,
            http_failure_reason(error, *http_status, *is_authentication_required),
        ),
        StartupOutcomeError::Cancelled => (None, "startup cancelled"),
    };
    warn!(
        ?http_status,
        reason,
        retry_after_ms = retry_after.as_millis(),
        "Apps MCP startup reconnect failed; continuing with cached tools"
    );
}

/// 普通 HTTP 连接只有一个启动任务。Apps 的多次重连共用同一标志，且不会发出省略提示。
pub(super) fn report_http_outcome(
    server_name: &str,
    gate: &AtomicBool,
    outcome: Result<(), &StartupOutcomeError>,
) {
    let apps = server_name == CODEX_APPS_MCP_SERVER_NAME;
    if apps && outcome.is_ok() {
        return;
    }
    let warned = gate.swap(true, Ordering::Relaxed);
    if apps && warned {
        return;
    }
    match outcome {
        Err(StartupOutcomeError::Failed {
            error,
            http_status,
            is_authentication_required,
            ..
        }) => {
            let reason = http_failure_reason(error, *http_status, *is_authentication_required);
            if warned {
                // 与 CLI 的 codex_mcp_startup 提示分开，避免同一次启动重复打扰用户。
                warn!(
                    ?server_name,
                    ?http_status,
                    reason,
                    "MCP server startup failed after grace period"
                );
            } else {
                warn!(target: "codex_mcp_startup", ?server_name, reason, "MCP server unavailable");
            }
        }
        Ok(()) if warned => info!(?server_name, "MCP server ready after grace period"),
        Err(StartupOutcomeError::Cancelled) if warned => {
            info!(
                ?server_name,
                "MCP server startup cancelled after grace period"
            );
        }
        _ => {}
    }
}

// 错误详情可能带端点和响应正文。沿用已有提示分类，仅输出固定文案，不参与重试决策。
fn http_failure_reason(
    detail: &str,
    http_status: Option<u16>,
    auth_required: bool,
) -> &'static str {
    if auth_required {
        "authentication required; sign in to the MCP server"
    } else if http_status == Some(403) {
        "HTTP 403 Forbidden"
    } else if http_status == Some(404) {
        "HTTP 404 Not Found"
    } else if http_status.is_some() {
        "HTTP response error"
    } else if detail.contains("certificate") {
        "TLS certificate error"
    } else if detail.contains("dns error") {
        "DNS lookup failed"
    } else if detail.contains("Connection refused") {
        "connection refused"
    } else if detail.contains("http/request failed") {
        "HTTP request failed"
    } else if detail.contains("timed out") {
        "startup timed out"
    } else {
        "initialization failed"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rmcp_client::CodexAppsStartupReconnect;
    use futures::FutureExt;
    use pretty_assertions::assert_eq;
    use std::sync::Arc;

    #[test]
    fn grace_warning_keeps_the_terminal_diagnostic_without_repeating_cli_output()
    -> anyhow::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(std::sync::Arc::new(file.reopen()?))
            .finish();
        let failure = StartupOutcomeError::Failed {
            error: "https://docs.invalid/mcp?private=omitted".to_string(),
            http_status: Some(503),
            retryable_since: None,
            retry_after: None,
            is_authentication_required: false,
            is_ema_authentication_required: false,
            shutdown: None,
        };
        tracing::subscriber::with_default(subscriber, || {
            for (name, outcome) in [
                ("failed", Err(&failure)),
                ("ready", Ok(())),
                ("cancelled", Err(&StartupOutcomeError::Cancelled)),
            ] {
                let gate = AtomicBool::new(false);
                report_http_omission(name, &gate);
                report_http_omission(name, &gate);
                report_http_outcome(name, &gate, outcome);
            }
            let early = AtomicBool::new(false);
            report_http_outcome("early", &early, Err(&failure));
            report_http_omission("early", &early);
        });
        let log = std::fs::read_to_string(file.path())?;
        assert_eq!(log.matches("MCP server unavailable").count(), 4);
        assert_eq!(log.matches("startup still pending").count(), 3);
        assert_eq!(log.matches("HTTP response error").count(), 2);
        assert!(log.contains("startup failed after grace period"));
        assert!(log.contains("503"));
        assert!(log.contains("ready after grace period"));
        assert!(log.contains("cancelled after grace period"));
        assert!(!log.contains("docs.invalid"));
        Ok(())
    }

    #[tokio::test]
    async fn apps_startup_reconnect_retains_the_error_without_logging_its_endpoint()
    -> anyhow::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(Arc::new(file.reopen()?))
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let detail = "https://docs.invalid/mcp?private=omitted";
        let reconnect = Arc::new(CodexAppsStartupReconnect::new(Arc::new(move || {
            futures::future::ready(Err(StartupOutcomeError::Failed {
                error: detail.to_string(),
                http_status: Some(503),
                retryable_since: None,
                retry_after: None,
                is_authentication_required: false,
                is_ema_authentication_required: false,
                shutdown: None,
            }))
            .boxed()
            .shared()
        })));
        let Err(error) = reconnect
            .reconnect_in_background()
            .expect("new attempt")
            .await
        else {
            panic!("fixture must fail");
        };
        assert!(error.to_string().contains(detail));
        let log = std::fs::read_to_string(file.path())?;
        assert!(log.contains("Apps MCP startup reconnect failed"));
        assert!(log.contains("503"));
        assert!(log.contains("HTTP response error"));
        assert!(!log.contains(detail));
        Ok(())
    }
}
