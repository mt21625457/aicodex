//! 多个会话共享同一目录时，响应流提示相互协调，主动刷新和新身份仍可立即发现模型。
use super::*;
use pretty_assertions::assert_eq;

async fn hint(manager: &OpenAiModelsManager, etag: &str) {
    manager
        .refresh_if_new_etag(etag.into(), DEFAULT_HTTP_CLIENT_FACTORY)
        .await;
}

#[tokio::test]
async fn timeouts_back_off_across_threads_and_rotating_hints_but_online_stays_live() {
    for explicit in [false, true] {
        let cache = Arc::new(TestModelsCache::default());
        let endpoint = Arc::new(TestModelsEndpoint {
            uses_codex_backend: true,
            etag: Some("published".into()),
            responses: Mutex::new(
                vec![
                    Err(CodexErr::RequestTimeout),
                    Ok(vec![remote_model("online", "Online", 0)]),
                    Ok(Vec::new()),
                ]
                .into(),
            ),
            ..TestModelsEndpoint::default()
        });
        let mut manager =
            OpenAiModelsManager::new_with_cache(cache.clone(), endpoint.clone(), None);
        if explicit {
            manager = manager.with_provider_catalog();
        }
        hint(&manager, "v1").await;
        hint(&manager, "v1").await;
        hint(&manager, "v2").await;
        assert_eq!(endpoint.fetch_count(), 1);
        assert!(cache.stored_entries().is_empty());
        assert!(manager.refreshed_model_catalog().is_none());

        let models = manager
            .raw_model_catalog(RefreshStrategy::Online, DEFAULT_HTTP_CLIENT_FACTORY)
            .await;
        assert!(models.models.iter().any(|model| model.slug == "online"));
        assert_eq!(endpoint.fetch_count(), 2);
        // 成功发布改变目录代次，原超时不能继续抑制后续更新。
        hint(&manager, "v3").await;
        assert_eq!(endpoint.fetch_count(), 3);
    }
}

#[tokio::test]
async fn optional_gateway_backs_off_only_after_timeout_and_never_promotes_a_stale_entry() {
    let cache = Arc::new(TestModelsCache::default());
    let endpoint = Arc::new(TestModelsEndpoint {
        supports_gateway_catalog: true,
        responses: Mutex::new(
            vec![
                Ok(vec![remote_model("old", "Old", 0)]),
                Err(CodexErr::RequestTimeout),
                Err(catalog_http_error(403)),
                Ok(vec![remote_model("recovered", "Recovered", 0)]),
            ]
            .into(),
        ),
        ..TestModelsEndpoint::default()
    });
    let manager = OpenAiModelsManager::new_with_cache(cache.clone(), endpoint.clone(), None);
    hint(&manager, "initial").await;
    let stored = cache.stored_entries();
    assert_eq!(stored.len(), 1);
    hint(&manager, "v1").await;
    hint(&manager, "v2").await;
    assert_eq!(endpoint.fetch_count(), 2);
    assert_eq!(cache.stored_entries(), stored);
    // 网络策略切换使用独立的准入。权限拒绝不是超时，仍按原语义失效。
    let other_http = HttpClientFactory::new(OutboundProxyPolicy::RespectSystemProxy);
    manager.refresh_if_new_etag("v3".into(), other_http).await;
    assert_eq!(endpoint.fetch_count(), 3);
    assert!(manager.refreshed_model_catalog().is_none());
    // 目录失效后，回到最初网络策略也可以立即刷新。
    hint(&manager, "v4").await;
    assert_eq!(endpoint.fetch_count(), 4);
    assert_eq!(
        manager.refreshed_model_catalog().unwrap()[0].slug,
        "recovered"
    );
}

#[derive(Debug, Default)]
struct DelayedEndpoint {
    calls: AtomicUsize,
    switched: AtomicBool,
    release: tokio::sync::Notify,
}

impl ModelsEndpointClient for DelayedEndpoint {
    fn identity(&self) -> Option<String> {
        Some(
            if self.switched.load(Ordering::SeqCst) {
                "second"
            } else {
                "first"
            }
            .to_string(),
        )
    }

    fn has_command_auth(&self) -> bool {
        false
    }

    fn uses_codex_backend(&self) -> ModelsEndpointFuture<'_, bool> {
        Box::pin(async { true })
    }

    fn list_models<'a>(
        &'a self,
        _version: &'a str,
        _http: HttpClientFactory,
    ) -> ModelsEndpointFuture<'a, CoreResult<ModelsEndpointResponse>> {
        Box::pin(async move {
            let identity = self.identity().unwrap();
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                self.release.notified().await;
            }
            Ok(ModelsEndpointResponse {
                models: vec![remote_model(&identity, "fixture", 0)],
                etag: None,
                identity,
            })
        })
    }
}

// 只推进一次 future，不依赖线程调度或网络耗时来制造重叠。被挂起时 future 的所有权仍归调用者。
async fn poll_once<F: Future>(mut work: Pin<&mut F>) -> bool {
    std::future::poll_fn(|cx| std::task::Poll::Ready(work.as_mut().poll(cx).is_pending())).await
}

#[tokio::test]
async fn concurrent_hints_share_one_fetch_even_without_a_response_etag() {
    for explicit in [false, true] {
        let endpoint = Arc::new(DelayedEndpoint::default());
        let mut manager = OpenAiModelsManager::new_without_cache(endpoint.clone(), None);
        if explicit {
            manager = manager.with_provider_catalog();
        }
        let mut first = Box::pin(hint(&manager, "same"));
        let mut second = Box::pin(hint(&manager, "same"));
        assert!(poll_once(first.as_mut()).await);
        assert!(poll_once(second.as_mut()).await);
        endpoint.release.notify_one();
        first.await;
        second.await;
        assert_eq!(endpoint.calls.load(Ordering::SeqCst), 1);
        assert_eq!(manager.refreshed_model_catalog().unwrap()[0].slug, "first");

        hint(&manager, "same").await;
        assert_eq!(endpoint.calls.load(Ordering::SeqCst), 2);
    }
}

#[tokio::test]
async fn cancellation_releases_waiters_without_replaying_an_old_hint_after_account_change() {
    for switch in [false, true] {
        let endpoint = Arc::new(DelayedEndpoint::default());
        let manager = OpenAiModelsManager::new_without_cache(endpoint.clone(), None);
        let mut first = Box::pin(hint(&manager, "same"));
        let mut second = Box::pin(hint(&manager, "same"));
        assert!(poll_once(first.as_mut()).await);
        assert!(poll_once(second.as_mut()).await);
        endpoint.switched.store(switch, Ordering::SeqCst);
        drop(first);
        second.await;
        if switch {
            assert_eq!(endpoint.calls.load(Ordering::SeqCst), 1);
            hint(&manager, "same").await;
        }
        assert_eq!(endpoint.calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            manager.refreshed_model_catalog().unwrap()[0].slug,
            if switch { "second" } else { "first" }
        );
    }
}
