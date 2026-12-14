//! 可选恢复字段不能破坏旧版生命周期快照，也不能把明确清除编码成字段缺失。
use super::ThreadRuntimeLifecycle;
use serde_json::json;
use ts_rs::TS;

#[test]
fn lifecycle_recovery_accepts_old_snapshots_and_serializes_explicit_clear() {
    let old = json!({"activeTurnId":"turn", "activeTurnStartedAt":1, "lastTerminalTurnId":null});
    let parsed: ThreadRuntimeLifecycle = serde_json::from_value(old).unwrap();
    assert!(parsed.recovery.is_none());
    let wire = serde_json::to_value(parsed).unwrap();
    assert_eq!(wire.get("recovery"), Some(&serde_json::Value::Null));
    assert!(ThreadRuntimeLifecycle::decl().contains("recovery: StreamRecovery | null"));
}

#[test]
fn retry_now_keeps_rpc_and_recovery_ids_separate_and_serializes_per_thread() {
    use crate::ClientRequest;
    use crate::ClientRequestSerializationScope;

    let wire = json!({
        "id": 31,
        "method": "turn/retryNow",
        "params": {"threadId":"thread", "turnId":"turn", "requestId":"request", "attempt":1}
    });
    let request: ClientRequest = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(
        request.serialization_scope(),
        Some(ClientRequestSerializationScope::Thread {
            thread_id: "thread".to_string()
        })
    );
    assert_eq!(serde_json::to_value(request).unwrap(), wire);
    for field in ["threadId", "turnId", "requestId", "attempt"] {
        let mut invalid = wire.clone();
        invalid["params"].as_object_mut().unwrap().remove(field);
        assert!(serde_json::from_value::<ClientRequest>(invalid).is_err());
    }
}

#[test]
fn retry_now_reports_accepted_stale_and_blocked_without_implicit_success() {
    use super::TurnRetryNowResponse;
    use super::TurnRetryNowStatus;

    for (status, name) in [
        (TurnRetryNowStatus::Accepted, "accepted"),
        (TurnRetryNowStatus::Stale, "stale"),
        (TurnRetryNowStatus::Blocked, "blocked"),
    ] {
        assert_eq!(
            serde_json::to_value(TurnRetryNowResponse { status }).unwrap(),
            json!({"status": name})
        );
    }
}
