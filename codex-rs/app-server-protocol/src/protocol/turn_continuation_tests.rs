//! 续做是带上轮条件的独立操作。客户端须从当前连接协商能力，不能靠版本号推断。
use crate::ClientRequest;
use crate::ClientRequestSerializationScope;
use crate::InitializeResponse;
use pretty_assertions::assert_eq;
use serde_json::json;

#[test]
fn turn_continue_capability_defaults_to_false_on_legacy_handshakes() -> anyhow::Result<()> {
    let mut legacy = json!({
        "userAgent": "test",
        "codexHome": std::env::temp_dir().join("turn-continue-protocol"),
        "platformFamily": "unix",
        "platformOs": "test"
    });
    let parsed: InitializeResponse = serde_json::from_value(legacy.clone())?;
    assert!(!parsed.supports_turn_continuation);
    assert_eq!(serde_json::to_value(parsed)?, legacy);
    legacy["supportsTurnContinuation"] = json!(true);
    let modern: InitializeResponse = serde_json::from_value(legacy)?;
    assert!(modern.supports_turn_continuation);
    Ok(())
}

#[test]
fn turn_continue_serializes_by_thread_and_rejects_extra_input() -> anyhow::Result<()> {
    let mut wire = json!({
        "id": 18,
        "method": "turn/continue",
        "params": { "threadId": "thread-1", "expectedPreviousTurnId": "turn-1" }
    });
    let request: ClientRequest = serde_json::from_value(wire.clone())?;
    assert_eq!(
        request.serialization_scope(),
        Some(ClientRequestSerializationScope::Thread {
            thread_id: "thread-1".to_string(),
        })
    );
    assert_eq!(serde_json::to_value(request)?, wire);
    for (field, value) in [
        ("input", json!([])),
        ("clientUserMessageId", json!("synthetic")),
        ("model", json!("another-model")),
        ("permissions", json!("another-profile")),
        ("additionalContext", json!({})),
        ("toolOutput", json!({})),
    ] {
        let mut invalid = wire.clone();
        invalid["params"][field] = value;
        assert!(serde_json::from_value::<ClientRequest>(invalid).is_err());
    }
    wire["params"] = json!({ "threadId": "thread-1" });
    assert!(serde_json::from_value::<ClientRequest>(wire).is_err());
    Ok(())
}
