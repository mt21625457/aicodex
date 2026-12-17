//! 可选详情不改变 usage 权威性，失败日志不包含后端原文或额度标识。
use super::*;
use std::sync::Arc;

#[tokio::test]
async fn optional_detail_failure_retains_reason_without_private_payload() -> anyhow::Result<()> {
    let capture = tempfile::NamedTempFile::new()?;
    let subscriber = tracing_subscriber::fmt()
        .with_writer(Arc::new(capture.reopen()?))
        .with_ansi(false)
        .without_time()
        .finish();
    // Keep a second dispatcher alive so parallel tests cannot disable this callsite globally.
    let _parallel_dispatch = tracing::Dispatch::new(
        tracing_subscriber::fmt()
            .with_max_level(tracing::level_filters::LevelFilter::OFF)
            .finish(),
    );
    {
        let _guard = tracing::subscriber::set_default(subscriber);
        let request = std::future::ready(Err(anyhow::anyhow!("private-fixture-body")));
        assert!(
            read_reset_credit_details(request, Duration::from_secs(5))
                .await
                .is_none()
        );
        let invalid = BackendRateLimitResetCreditsDetails {
            available_count: 1,
            credits: vec![BackendRateLimitResetCreditDetails {
                id: "private-fixture-id".into(),
                reset_type: "codex_rate_limits".into(),
                status: "available".into(),
                granted_at: "private-fixture-time".into(),
                expires_at: None,
                title: None,
                description: None,
            }],
        };
        let request = std::future::ready(Ok(invalid));
        assert!(
            read_reset_credit_details(request, Duration::from_secs(5))
                .await
                .is_none()
        );
        assert!(
            read_reset_credit_details(std::future::pending(), Duration::ZERO)
                .await
                .is_none()
        );
    }
    let output = std::fs::read_to_string(capture.path())?;
    assert!(output.contains("account.reset_credit_details_unavailable"));
    assert!(output.contains("usage"));
    for stage in ["request", "parse", "timeout"] {
        assert!(output.contains(&format!("stage=\"{stage}\"")));
    }
    assert!(!output.contains("private-fixture"));
    Ok(())
}

#[tokio::test]
async fn successful_empty_details_are_distinct_from_unavailable() {
    let details = BackendRateLimitResetCreditsDetails {
        available_count: 0,
        credits: Vec::new(),
    };
    let actual =
        read_reset_credit_details(std::future::ready(Ok(details)), Duration::from_secs(5)).await;
    let summary = actual.expect("valid empty details");
    assert_eq!(summary.available_count, 0);
    assert_eq!(summary.credits, Some(Vec::new()));
}
