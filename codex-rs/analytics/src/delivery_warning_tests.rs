//! Verify that dropped events and failed HTTP deliveries keep private data out of diagnostics.
use super::sample_regular_track_event;
use crate::client::AnalyticsEventsDestination;
use crate::client::send_track_events_request;
use crate::facts::AnalyticsFact;
use crate::facts::CustomAnalyticsFact;
use crate::reducer::AnalyticsReducer;
use std::sync::Arc;
use std::sync::Mutex;
use tracing::Subscriber;
use tracing::span::Id;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;

#[derive(Clone, Default)]
struct Diagnostics(Arc<Mutex<String>>);

impl Subscriber for Diagnostics {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        (metadata.target().starts_with("codex_analytics")
            && metadata.level() == &tracing::Level::WARN)
            || (metadata.target().starts_with("codex_http_client")
                && metadata.level() <= &tracing::Level::DEBUG)
    }
    fn event(&self, event: &tracing::Event<'_>) {
        let mut output = self.0.lock().unwrap();
        event.record(
            &mut |field: &tracing::field::Field, value: &dyn std::fmt::Debug| {
                output.push_str(&format!("{}={value:?} ", field.name()));
            },
        );
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

#[tokio::test]
async fn missing_connection_drops_event_without_logging_thread() {
    // Keep a second dispatcher alive so parallel tests cannot disable this callsite globally.
    let _parallel_dispatch = tracing::Dispatch::new(Diagnostics::default());
    let diagnostics = Diagnostics::default();
    let _guard = tracing::subscriber::set_default(diagnostics.clone());
    let mut out = Vec::new();
    let input = crate::ThreadHintStatusEvent {
        thread_id: "private-fixture".into(),
        status: crate::ThreadHintStatus::Failed,
        occurred_at_ms: 1,
    };
    AnalyticsReducer::default()
        .ingest(
            AnalyticsFact::Custom(CustomAnalyticsFact::ThreadHintStatus(Box::new(input))),
            &mut out,
        )
        .await;
    assert!(out.is_empty());
    let output = diagnostics.0.lock().unwrap();
    assert!(output.contains("analytics.missing_context"));
    assert!(output.contains("thread_connection"));
    assert!(!output.contains("private-fixture"));
}

#[tokio::test]
async fn http_failure_records_status_without_private_data_or_resend() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/analytics-events/events"))
        .respond_with(
            ResponseTemplate::new(503)
                .insert_header("x-fixture-header", "private-fixture-header")
                .set_body_string("private-fixture-body"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let destination = AnalyticsEventsDestination::Http {
        base_url: server.uri().into(),
        api_key_headers: Default::default(),
    };
    let _parallel_dispatch = tracing::Dispatch::new(Diagnostics::default());
    let diagnostics = Diagnostics::default();
    let _guard = tracing::subscriber::set_default(diagnostics.clone());
    let factory = codex_http_client::HttpClientFactory::new(
        codex_http_client::OutboundProxyPolicy::ReqwestDefault,
    );
    send_track_events_request(
        &codex_login::CodexAuth::create_dummy_chatgpt_auth_for_testing(),
        &destination,
        vec![sample_regular_track_event("private-fixture-thread")],
        &factory,
        /*product_sku*/ None,
        /*runtime_auth*/ None,
    )
    .await;
    server.verify().await;
    let output = diagnostics.0.lock().unwrap();
    assert!(output.contains("codex.analytics.delivery_failed"));
    assert!(output.contains("reason=\"5xx\""));
    assert!(output.contains("event_count=1"));
    assert!(output.contains("http_status"));
    assert!(output.contains("503"));
    assert!(!output.contains("private-fixture"));
    assert!(!output.contains(&server.uri()));
}
