//! Scope the routing token and HTTP pool to one owner and turn. Rebuild and sign every request.

use super::CurrentClientSetup;
use super::compaction::CompactionDispatch;
use codex_api::ReqwestTransport;
use codex_http_client::HttpClient;
use codex_http_client::HttpClientFactory;
use codex_http_client::HttpClientReuseKey;
use codex_login::AuthOwner;
use codex_login::default_client::ClientRedirectPolicy;
use codex_login::default_client::create_responses_client_for_route;
use codex_login::default_client::create_single_attempt_responses_client_for_route;
use codex_login::default_client::default_headers;
use codex_model_provider::ResponsesConnectionKey;
use codex_protocol::error::Result;
use std::sync::Arc;
use std::sync::OnceLock;
use tokio::sync::oneshot;

pub(crate) struct ResponsesTurnState {
    pub(super) owner: Option<AuthOwner>,
    pub(super) token: Arc<OnceLock<String>>,
    pub(super) http: ResponsesTransportCache,
    pub(super) compaction: CompactionDispatch,
}

impl ResponsesTurnState {
    pub(crate) fn new(owner: Option<AuthOwner>, token: Option<String>) -> Self {
        Self {
            owner,
            token: Arc::new(token.map(OnceLock::from).unwrap_or_default()),
            http: ResponsesTransportCache::default(),
            compaction: CompactionDispatch::default(),
        }
    }
}

/// Whether transport preparation could have yielded to another turn.
#[derive(PartialEq, Eq)]
pub(super) enum TransportPreparation {
    Immediate,
    Blocking,
}

/// Keep the unused cache small on turns that use WebSockets exclusively.
#[derive(Default)]
pub(super) struct ResponsesTransportCache(Option<Box<CachedTransport>>);

struct CachedTransport {
    key: TransportKey,
    client: HttpClient,
    settings: Arc<HttpClientReuseKey>,
    completed: Option<oneshot::Receiver<()>>,
}

#[derive(PartialEq, Eq)]
struct TransportKey {
    wake_generation: u64,
    connection: ResponsesConnectionKey,
    runtime_id: Option<String>,
    redirects: ClientRedirectPolicy,
    prevent_replay: bool,
    factory: HttpClientFactory,
}

impl ResponsesTransportCache {
    pub(super) fn is_wake_generation_current(&self) -> bool {
        self.0
            .as_ref()
            .is_none_or(|cached| cached.key.wake_generation == crate::desktop_wake::generation())
    }

    /// A failed open, early EOF or cancellation leaves the receiver unsignalled.
    pub(super) fn start_request(&mut self) -> Option<oneshot::Sender<()>> {
        let cached = self.0.as_mut()?;
        let (tx, rx) = oneshot::channel();
        cached.completed = Some(rx);
        Some(tx)
    }

    pub(super) async fn for_request(
        &mut self,
        setup: &CurrentClientSetup,
        compaction: &CompactionDispatch,
    ) -> Result<(ReqwestTransport, TransportPreparation)> {
        let settings = setup.http_client_factory.reuse_key().await;
        let key = TransportKey {
            wake_generation: crate::desktop_wake::generation(),
            connection: ResponsesConnectionKey::new(&setup.api_provider, setup.auth_revision),
            runtime_id: setup.runtime_id.clone(),
            redirects: setup.http_redirect_policy(),
            prevent_replay: compaction.is_bound(),
            factory: setup.http_client_factory.clone(),
        };
        let mut previous = self.0.take();
        if let Some(cached) = &mut previous
            && settings.as_ref() == Some(cached.settings.as_ref())
            && cached.key == key
            && cached
                .completed
                .as_mut()
                .is_none_or(|rx| rx.try_recv().is_ok())
            && cached.client.has_default_headers(&default_headers())
        {
            let client = cached.client.clone();
            self.0 = previous;
            // On macOS even a cache hit waits for the proxy and trust checks.
            let preparation = if cfg!(target_os = "macos") {
                TransportPreparation::Blocking
            } else {
                TransportPreparation::Immediate
            };
            return Ok((ReqwestTransport::from_http_client(client), preparation));
        }

        drop(previous);
        // Proxy discovery may outlive cancellation. Keep it off the runtime
        // without holding the shared client-build permit across unrelated turns.
        let factory = key.factory.clone();
        let url = setup.api_provider.url_for_path("/responses");
        let settings = settings.map(Arc::new);
        let build_settings = settings.clone();
        let client = tokio::task::spawn_blocking(move || {
            if key.prevent_replay {
                create_single_attempt_responses_client_for_route(&factory, &url, build_settings)
            } else {
                create_responses_client_for_route(&factory, &url, key.redirects, build_settings)
            }
        })
        .await?
        .map_err(std::io::Error::from)?;
        if let Some(settings) = settings {
            self.0 = Some(Box::new(CachedTransport {
                key,
                client: client.clone(),
                settings,
                completed: None,
            }));
        }
        Ok((
            ReqwestTransport::from_http_client(client),
            TransportPreparation::Blocking,
        ))
    }
}
