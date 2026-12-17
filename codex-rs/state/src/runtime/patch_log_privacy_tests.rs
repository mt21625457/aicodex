//! 使用隔离 SQLite 验证原始落盘内容；只验证查询投影会漏掉实际持久化泄露。
use super::*;
use crate::log_db;
use codex_utils_absolute_path::test_support::PathExt;
use pretty_assertions::assert_eq;
use tracing_subscriber::Layer;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

const TARGET: &str = "codex_core::tools::router";
const RAW: &str = "apply_patch verification failed: Failed to find expected lines in /fixture/private.txt:\nfirst-private-line\nsecond-private-line";
const SAFE: &str = "code=app_server.patch.verification_failed";

struct FailIfDropped;
impl log_db::LogWriteFailureReporter for FailIfDropped {
    fn report_failure(&self, diagnostic: &str) {
        panic!("log write failed: {diagnostic}");
    }
}

async fn persisted_bodies(runtime: &StateRuntime) -> anyhow::Result<Vec<String>> {
    Ok(
        sqlx::query_scalar("SELECT feedback_log_body FROM logs ORDER BY id")
            .fetch_all(runtime.diagnostic_logs_pool()?)
            .await?,
    )
}

#[tokio::test]
async fn tracing_redacts_multiline_patch_before_truncating_and_persisting() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let runtime = StateRuntime::init(
        SqliteConfig::new_for_testing(home.path().abs()),
        "test-provider".to_string(),
    )
    .await?;
    let layer = log_db::start(runtime.clone(), Arc::new(FailIfDropped));
    {
        let _guard = tracing_subscriber::registry()
            .with(
                layer
                    .clone()
                    .with_filter(Targets::new().with_target(TARGET, tracing::Level::TRACE)),
            )
            .set_default();
        // 超长父 span 不能把识别标识挤出持久化预算后留下父路径。
        for extra in [
            String::new(),
            "x".repeat(crate::model::MAX_PERSISTED_LOG_BODY_BYTES),
        ] {
            tracing::info_span!(target: TARGET, "run", thread_id = "fixture", cwd = "/fixture/context", %extra)
                .in_scope(|| tracing::error!(target: TARGET, error = %RAW));
        }
        // Display 格式下 tool_name 可在父 span 的末尾，错误本身也可能没有校验前缀。
        tracing::info_span!(target: TARGET, "run", thread_id = "fixture", cwd = "/fixture/context", tool_name = %"apply_patch")
            .in_scope(|| tracing::error!(target: TARGET, error = "blocked /fixture/private.txt"));
        tracing::error!(target: TARGET, thread_id = "fixture", "unrelated error mentions apply_patch verification failed: in a sample");
    }
    layer.flush().await;
    assert!(!layer.has_write_failure());
    let bodies = persisted_bodies(&runtime).await?;
    assert_eq!(bodies.len(), 4);
    assert_eq!(bodies[0], SAFE);
    assert_eq!(bodies[1], SAFE);
    assert_eq!(bodies[2], SAFE);
    assert!(bodies[3].contains("unrelated error"));
    assert!(bodies[3].contains("in a sample"));
    let feedback = String::from_utf8(runtime.query_feedback_logs("fixture").await?)?;
    assert_eq!(feedback.matches(SAFE).count(), 3);
    assert!(feedback.contains("unrelated error"));
    assert!(!feedback.contains("/fixture/"));
    assert!(!feedback.contains("private-line"));
    Ok(())
}

#[tokio::test]
async fn direct_insert_and_historical_feedback_protect_both_body_sources() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let runtime = StateRuntime::init(
        SqliteConfig::new_for_testing(home.path().abs()),
        "test-provider".to_string(),
    )
    .await?;
    let mut entry = LogEntry {
        ts: Utc::now().timestamp(),
        ts_nanos: 0,
        level: "ERROR".to_string(),
        target: TARGET.to_string(),
        message: Some(RAW.to_string()),
        feedback_log_body: None,
        thread_id: Some("fixture".to_string()),
        process_uuid: Some("fixture-process".to_string()),
        module_path: None,
        file: None,
        line: None,
    };
    runtime.insert_log(&entry).await?;
    entry.feedback_log_body = Some(format!("run{{cwd=/fixture/context}}: error={RAW}"));
    entry.thread_id = None;
    runtime.insert_log(&entry).await?;
    assert_eq!(persisted_bodies(&runtime).await?, vec![SAFE, SAFE]);

    // 模拟升级前同进程无 thread_id 的旧行，校验普通读取和反馈都不改写存储。
    sqlx::query("UPDATE logs SET feedback_log_body = ? WHERE thread_id IS NULL")
        .bind(RAW)
        .execute(runtime.diagnostic_logs_pool()?)
        .await?;
    let logs = runtime.query_logs(&LogQuery::default()).await?;
    assert_eq!(logs.len(), 2);
    assert!(logs.iter().all(|row| row.message.as_deref() == Some(SAFE)));
    let feedback = String::from_utf8(runtime.query_feedback_logs("fixture").await?)?;
    assert_eq!(feedback.matches(SAFE).count(), 2);
    assert!(!feedback.contains("/fixture/"));
    assert!(!feedback.contains("private-line"));
    assert_eq!(persisted_bodies(&runtime).await?, vec![SAFE, RAW]);
    Ok(())
}
