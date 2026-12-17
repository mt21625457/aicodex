//! 工具返回值供模型修订补丁，tracing 只接收受控分类。不要把原始错误交给 instrument(err)。
use crate::function_tool::FunctionCallError;
use codex_protocol::ThreadId;

const ROUTER_TARGET: &str = "codex_core::tools::router";

/// 直接补丁和经 shell 拦截的补丁共用此入口。显式根事件避免反馈日志继承带 cwd 的外层 span。
pub(super) fn record_dispatch_error(
    thread_id: ThreadId,
    is_patch: bool,
    error: &FunctionCallError,
) {
    let detail = match error {
        FunctionCallError::RespondToModel(reason)
        | FunctionCallError::FailedBeforeExecution(reason)
        | FunctionCallError::Blocked(reason)
        | FunctionCallError::Fatal(reason) => reason.as_str(),
        FunctionCallError::MissingLocalShellCallId => "",
    };
    if let Some(reason) = detail.strip_prefix("apply_patch verification failed: ") {
        tracing::error!(
            target: ROUTER_TARGET,
            parent: None,
            thread_id = %thread_id,
            code = patch_failure_code(reason),
            "apply_patch verification failed"
        );
    } else if is_patch {
        // 非校验错误也可能带路径或工具输入，不能按原文输出。
        tracing::error!(
            target: ROUTER_TARGET,
            parent: None,
            thread_id = %thread_id,
            code = "tool.apply_patch.dispatch_failed",
            "apply_patch dispatch failed"
        );
    } else {
        tracing::error!(target: ROUTER_TARGET, error = %error);
    }
}

/// FunctionCallError 只携带展示文本。只读首行投影桌面已识别的固定诊断码，不参与业务分支或重试。
fn patch_failure_code(reason: &str) -> &'static str {
    let first = reason.lines().next().unwrap_or("").trim();
    if first.starts_with("Failed to find expected lines in ")
        || first.starts_with("Failed to find context '")
    {
        return "app_server.patch.expected_lines_not_found";
    }
    if first.starts_with("Failed to read file to update ")
        && let Some((_, cause)) = first.rsplit_once(": ")
    {
        if cause.starts_with("invalid utf-8 sequence")
            || cause == "file is not valid UTF-8 and no supported legacy text encoding matched"
        {
            return "app_server.patch.non_utf8";
        }
        if matches!(
            cause,
            "No such file or directory" | "No such file or directory (os error 2)"
        ) {
            return "app_server.patch.target_not_found";
        }
    }
    if first.starts_with("invalid patch: multiple operations target ") {
        return "app_server.patch.duplicate_target";
    }
    if ["invalid patch", "invalid hunk", "malformed patch"]
        .iter()
        .any(|prefix| {
            first
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', ':']))
        })
    {
        return "app_server.patch.invalid_format";
    }
    "app_server.patch.verification_failed"
}

#[cfg(test)]
mod patch_log_privacy {
    use super::*;
    use codex_feedback::CodexFeedback;
    use pretty_assertions::assert_eq;
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;

    #[test]
    fn feedback_excludes_intercepted_patch_and_its_parent_context() -> anyhow::Result<()> {
        let feedback = CodexFeedback::new();
        let _guard = tracing_subscriber::registry()
            .with(feedback.logger_layer())
            .set_default();
        let thread_id = ThreadId::new();
        let detail = "apply_patch verification failed: Failed to find expected lines in /fixture/private.txt:\nfirst-private\nsecond-private";
        let error = FunctionCallError::FailedBeforeExecution(detail.to_string());
        tracing::info_span!("dispatch", cwd = "/fixture/context").in_scope(|| {
            record_dispatch_error(thread_id, /*is_patch*/ false, &error);
            record_dispatch_error(
                thread_id,
                /*is_patch*/ true,
                &FunctionCallError::Blocked("private-detail".to_string()),
            );
        });
        let ordinary = "ordinary diagnostic mentions apply_patch verification failed: in a sample";
        record_dispatch_error(
            thread_id,
            /*is_patch*/ false,
            &FunctionCallError::RespondToModel(ordinary.to_string()),
        );

        assert_eq!(error.to_string(), detail);
        let logs = String::from_utf8(feedback.snapshot(None).log_attachment(None).buffer)?;
        assert!(logs.contains("app_server.patch.expected_lines_not_found"));
        assert!(logs.contains("tool.apply_patch.dispatch_failed"));
        assert!(logs.contains(&thread_id.to_string()));
        assert!(logs.contains(ordinary));
        assert!(!logs.contains("/fixture/"));
        assert!(!logs.contains("private"));
        Ok(())
    }

    #[test]
    fn classification_only_uses_the_first_line() {
        for (reason, code) in [
            (
                "invalid patch: multiple operations target /fixture/private",
                "app_server.patch.duplicate_target",
            ),
            (
                "Failed to read file to update /fixture/private: No such file or directory (os error 2)",
                "app_server.patch.target_not_found",
            ),
            (
                "Failed to read file to update /fixture/private: invalid utf-8 sequence of 1 bytes from index 5",
                "app_server.patch.non_utf8",
            ),
            (
                "Failed to read file to update /fixture/private: file is not valid UTF-8 and no supported legacy text encoding matched",
                "app_server.patch.non_utf8",
            ),
            (
                "Failed to find context 'synthetic' in /fixture/private",
                "app_server.patch.expected_lines_not_found",
            ),
            (
                "invalid hunk at line 2, synthetic",
                "app_server.patch.invalid_format",
            ),
            (
                "unknown issue\ninvalid hunk at line 2",
                "app_server.patch.verification_failed",
            ),
        ] {
            assert_eq!(patch_failure_code(reason), code);
        }
    }
}
