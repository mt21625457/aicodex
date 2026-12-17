//! 流响应里的目录变更提示由各线程独立调度，多个线程却可共享同一份目录。
//! 本模块只协调提示产生的刷新。主动读取、登录后的刷新和首次目录加载不参加退避。

use std::sync::atomic::AtomicU64;

use super::*;
use tokio::time::Instant;

const TIMEOUT_BACKOFF: Duration = Duration::from_secs(30);

/// 管理器已隔离提供方和 originator。账号、凭据代次或网络策略变化后不复用旧结论。
#[derive(PartialEq, Eq)]
struct Scope {
    identity: String,
    auth_generation: Option<u64>,
    http: HttpClientFactory,
}

struct Attempt {
    scope: Scope,
    generation: u64,
    next_arrival: u64,
    completed: Instant,
    hint: String,
    timeout: bool,
}

/// 仅保留一条协调记录。ETag 不参与索引，也不进入调试输出。
#[derive(Default)]
struct HintHistory(Option<Attempt>);

#[derive(Debug, Default)]
pub(super) struct HintRefresh {
    next_arrival: AtomicU64,
    history: Mutex<HintHistory>,
}

impl fmt::Debug for HintHistory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HintHistory").finish_non_exhaustive()
    }
}

impl HintHistory {
    fn skip_reason(
        &self,
        scope: Option<&Scope>,
        generation: u64,
        etag: &str,
        arrival: u64,
    ) -> Option<&'static str> {
        let previous = self.0.as_ref()?;
        if previous.generation != generation || Some(&previous.scope) != scope {
            return None;
        }
        // 超时表示端点未及时响应；持续变化的提示也不能让各个线程反复探测同一端点。
        if previous.timeout {
            return (previous.completed.elapsed() < TIMEOUT_BACKOFF).then_some("timeout_backoff");
        }
        // 有些端点返回有效目录但不附 ETag，只有确实重叠的相同提示才共享这次完成。
        // 到达顺序可以区分使用同一个时钟刻度的调用。
        (arrival < previous.next_arrival && previous.hint == etag).then_some("coalesced")
    }
}

impl OpenAiModelsManager {
    fn hint_scope(&self, http: &HttpClientFactory) -> Option<Scope> {
        Some(Scope {
            identity: self.endpoint_client.identity()?,
            auth_generation: self
                .auth_manager
                .as_ref()
                .map(|manager| manager.auth_change_state_receiver().borrow().generation),
            http: http.clone(),
        })
    }

    /// 协调锁只归后台提示所有。顺序始终为提示锁、提供方锁、短期快照锁。
    /// 取消时自动释放，未完成的请求不能留下退避，等待者会重新检查身份和目录代次。
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serialize only ETag hints for one manager; release on completion or cancellation."
    )]
    pub(super) async fn refresh_if_new_etag(&self, etag: String, http: HttpClientFactory) {
        let arrival = self
            .etag_refresh
            .next_arrival
            .fetch_add(1, Ordering::Relaxed);
        let scope = self.hint_scope(&http);
        let mut history = self.etag_refresh.history.lock().await;
        let _catalog_guard = self.catalog_source.refresh_lock().await;
        let (identity, current_etag, generation) = {
            let current = self.remote_models.read().await;
            (
                current.entry.identity.clone(),
                current.entry.etag.clone(),
                current.generation,
            )
        };
        if scope != self.hint_scope(&http) {
            tracing::debug!(
                operation = "models.refresh",
                trigger = "etag",
                outcome = "scope_changed"
            );
            return;
        }
        let identity = identity.filter(|id| scope.as_ref().is_some_and(|key| key.identity == *id));
        let comparison = match (identity.as_deref(), current_etag.as_deref()) {
            (Some(_), Some(cached)) if cached == etag => "match",
            (Some(_), Some(_)) => "mismatch",
            _ => "no_baseline",
        };
        if let Some(metrics) = codex_otel::global() {
            let _ = metrics.counter(
                "codex.remote_models.etag_hint",
                /*inc*/ 1,
                &[("result", comparison)],
            );
        }
        if let Some(identity) = identity.filter(|_| comparison == "match") {
            if let Some(cache) = self.settings.cache.as_ref()
                && cache
                    .refresh_ttl(&crate::client_version_to_whole(), &identity, &etag)
                    .await
                    .is_err()
            {
                error!(
                    operation = "models.refresh_ttl",
                    trigger = "etag",
                    "failed to renew cache TTL"
                );
            }
            return;
        }
        if let Some(outcome) = history.skip_reason(scope.as_ref(), generation, &etag, arrival) {
            tracing::debug!(
                operation = "models.refresh",
                trigger = "etag",
                comparison,
                outcome
            );
            return;
        }

        let started = Instant::now();
        let result = CatalogLookupPurpose::Maintenance
            .scope(
                self.load_catalog_locked(CatalogLoadMode::Refresh(RefreshStrategy::Online), &http),
            )
            .await;
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let (published, timeout) = match result {
            Ok(Resolution::Fetched(Some(published))) => (published, false),
            Ok(Resolution::OptionalTimeout) => {
                tracing::debug!(
                    operation = "models.refresh",
                    trigger = "etag",
                    comparison,
                    elapsed_ms,
                    backoff_secs = TIMEOUT_BACKOFF.as_secs(),
                    outcome = "timeout",
                    "optional gateway model catalog request timed out"
                );
                (generation, true)
            }
            Err(error) if matches!(error.details(), CodexErrorDetails::RequestTimeout) => {
                error!(target: "codex_models_manager::manager", operation = "models.refresh",
                    trigger = "etag", comparison, elapsed_ms, backoff_secs = TIMEOUT_BACKOFF.as_secs(),
                    "failed to refresh available models: request timed out");
                (generation, true)
            }
            Err(error) => {
                error!(target: "codex_models_manager::manager", operation = "models.refresh",
                    trigger = "etag", comparison, elapsed_ms, error_kind = ?codex_protocol::error::CodexErrKind::from(&error),
                    "failed to refresh available models");
                return;
            }
            _ => return,
        };
        history.0 = scope.map(|scope| Attempt {
            scope,
            generation: published,
            next_arrival: self.etag_refresh.next_arrival.load(Ordering::Relaxed),
            completed: Instant::now(),
            hint: etag,
            timeout,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_http_client::OutboundProxyPolicy;

    #[test]
    fn timeout_expires_and_never_crosses_auth_generations() {
        let scope = |auth_generation| Scope {
            identity: "fixture-id".into(),
            auth_generation: Some(auth_generation),
            http: HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        };
        let now = Instant::now();
        let mut history = HintHistory(Some(Attempt {
            scope: scope(1),
            generation: 5,
            next_arrival: 1,
            completed: now,
            hint: "fixture-tag".into(),
            timeout: true,
        }));
        assert_eq!(
            history.skip_reason(Some(&scope(1)), 5, "new", 0),
            Some("timeout_backoff")
        );
        assert_eq!(history.skip_reason(Some(&scope(2)), 5, "new", 0), None);
        assert_eq!(history.skip_reason(None, 5, "new", 0), None);
        assert!(!format!("{history:?}").contains("fixture"));
        history.0.as_mut().unwrap().completed = now - TIMEOUT_BACKOFF;
        assert_eq!(history.skip_reason(Some(&scope(1)), 5, "new", 0), None);
    }

    #[test]
    fn successful_attempt_only_coalesces_overlapping_matching_hints() {
        let scope = Scope {
            identity: "fixture-id".into(),
            auth_generation: Some(1),
            http: HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        };
        let history = HintHistory(Some(Attempt {
            scope,
            generation: 5,
            next_arrival: 2,
            completed: Instant::now(),
            hint: "fixture-tag".into(),
            timeout: false,
        }));
        let scope = &history.0.as_ref().unwrap().scope;
        assert_eq!(
            history.skip_reason(Some(scope), 5, "fixture-tag", 1),
            Some("coalesced")
        );
        assert_eq!(history.skip_reason(Some(scope), 5, "fixture-tag", 2), None);
        assert_eq!(history.skip_reason(Some(scope), 5, "new", 1), None);
        assert_eq!(history.skip_reason(Some(scope), 6, "fixture-tag", 1), None);
    }
}
