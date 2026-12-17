//! Read-only connection state; observing a server must not start it.

use std::collections::HashMap;

use codex_protocol::mcp::McpServerConnectionStatus;

use super::McpConnectionSet;
use crate::McpServerKey;
use crate::server::McpServerConnectionIdentity;

impl McpConnectionSet {
    pub(crate) fn has_failed_startup_for_retry(&self) -> bool {
        self.servers.values().any(|view| {
            let client = &view.connection.client;
            // Apps manages its own reconnects. Leave pending handshakes alone.
            client.startup_reconnect.is_none()
                && !client.cancel_token.is_cancelled()
                && matches!(
                    client.client.peek(),
                    Some(Err(error @ super::StartupOutcomeError::Failed { .. }))
                        if !error.is_authentication_required()
                )
        })
    }

    /// 只检查现有连接。状态页可等待同一线程正在进行的握手，不能唤醒休眠连接，
    /// 也不能在凭据可能变化或上次启动已失败时阻止独立的重新发现。
    pub(crate) async fn has_reusable_status_catalog(&self, key: &McpServerKey) -> bool {
        let Some(view) = self.servers.get(key) else {
            return false;
        };
        let connection = &view.connection;
        !connection.startup_is_dormant()
            && connection
                .identity
                .as_ref()
                .is_some_and(McpServerConnectionIdentity::has_fixed_status_credentials)
            && matches!(
                connection.client.connection_status().await,
                McpServerConnectionStatus::Starting | McpServerConnectionStatus::Connected
            )
    }

    pub(crate) async fn connection_statuses(
        &self,
    ) -> HashMap<McpServerKey, McpServerConnectionStatus> {
        use McpServerConnectionStatus as Status;

        let mut statuses = self
            .disabled_servers
            .iter()
            .map(|name| (name.clone(), Status::Disabled))
            .collect::<HashMap<_, _>>();
        for (name, view) in &self.servers {
            let connection = &view.connection;
            let client = &connection.client;
            let status = if connection.startup_is_dormant() && !client.cancel_token.is_cancelled() {
                Status::NotStarted
            } else {
                client.connection_status().await
            };
            statuses.insert(name.to_owned(), status);
        }
        statuses
    }
}
