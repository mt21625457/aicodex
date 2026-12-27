use super::*;
use pretty_assertions::assert_eq;
use serde_json::json;

fn completed(interrupted: bool) -> ResponseEvent {
    ResponseEvent::Completed {
        interrupted,
        response_id: "sample".to_string(),
        engine_timing: None,
        token_usage: None,
        usage_metadata: None,
        reasoning_removals: None,
        end_turn: Some(true),
        provider_stop_reason: None,
    }
}

fn cited_message(text: &str) -> ResponseItem {
    serde_json::from_value(json!({
        "type": "message", "role": "assistant", "content": [{
            "type": "output_text_with_citations", "text": text,
            "citations": [{"provider": "archive", "type": "url", "citedText": "evidence"}]
        }]
    }))
    .unwrap()
}

#[tokio::test]
async fn sample_streams_cited_prefix_once_and_discards_interrupted_answers() {
    for was_interrupted in [false, true] {
        let stream = Box::pin(futures::stream::iter(vec![
            Ok(ResponseEvent::OutputItemAdded(cited_message("Cited"))),
            Ok(ResponseEvent::OutputTextDelta(" answer".into())),
            Ok(ResponseEvent::OutputItemDone(cited_message(
                "Cited answer.",
            ))),
            Ok(completed(was_interrupted)),
        ]));
        let (tx, mut rx) = mpsc::channel(8);
        let result = collect_response(stream, Some(&tx)).await.unwrap();
        assert_eq!(rx.try_recv().as_deref(), Ok("Cited"));
        assert_eq!(rx.try_recv().as_deref(), Ok(" answer"));
        assert_eq!(rx.try_recv().as_deref(), Ok("."));
        assert!(rx.try_recv().is_err());
        assert_eq!(result.response_id, "sample");
        assert_eq!(
            result.text.as_deref(),
            (!was_interrupted).then_some("Cited answer.")
        );
    }
}

#[tokio::test]
async fn sample_collects_cited_text_and_enforces_the_same_output_limit() {
    let stream = Box::pin(futures::stream::iter(vec![
        Ok(ResponseEvent::OutputItemDone(cited_message(
            "Cited answer.",
        ))),
        Ok(completed(/*interrupted*/ false)),
    ]));
    assert_eq!(
        collect_response(stream, /*deltas*/ None)
            .await
            .unwrap()
            .text
            .as_deref(),
        Some("Cited answer.")
    );

    let stream = Box::pin(futures::stream::iter(vec![
        Ok(ResponseEvent::OutputItemDone(cited_message(
            &"x".repeat(MAX_OUTPUT_BYTES + 1),
        ))),
        Ok(completed(/*interrupted*/ false)),
    ]));
    assert!(
        collect_response(stream, /*deltas*/ None)
            .await
            .unwrap_err()
            .message
            .contains("sample output exceeds limit")
    );
}

#[tokio::test]
async fn sample_cited_text_does_not_hide_a_tool_attempt() {
    let tool = serde_json::from_value(json!({
        "type": "function_call", "name": "shell", "call_id": "call", "arguments": "{}"
    }))
    .unwrap();
    let stream = Box::pin(futures::stream::iter(vec![
        Ok(ResponseEvent::OutputItemDone(cited_message(
            "Cited answer.",
        ))),
        Ok(ResponseEvent::OutputItemAdded(tool)),
        Ok(completed(/*interrupted*/ false)),
    ]));
    assert_eq!(
        collect_response(stream, /*deltas*/ None)
            .await
            .unwrap()
            .text,
        None
    );
}
