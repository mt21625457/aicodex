//! 旧模型在压缩前被网关拒绝时，只允许所选模型重做摘要；不能代用户重发本轮正文。
use super::*;
use core_test_support::responses::ev_response_created;
use core_test_support::test_codex::TestCodex;
use pretty_assertions::assert_eq;
use wiremock::ResponseTemplate;

const OLD: &str = "deepseek-flash";
const SELECTED: &str = "gpt-6.2-sol";
const ORIGINAL: &str = "balance-test-original-input";
const PENDING: &str = "balance-test-next-input";

#[derive(Clone, Copy, PartialEq, Eq)]
enum TargetReply {
    Summary,
    FinalAfterCommentary,
    Commentary,
    PartialAnswer,
    EmptyFinal,
    IncompleteMessage,
    NeedsFollowUp,
    AlsoRejected,
    EmptyCompletion,
    Overflow,
    Unavailable,
    Redirect,
    Tool,
    Partial,
}

fn phased_message(id: &str, text: &str, phase: &str, status: &str) -> serde_json::Value {
    let mut event = ev_assistant_message(id, text);
    event["item"]["phase"] = json!(phase);
    event["item"]["status"] = json!(status);
    event
}

fn insufficient_balance() -> ResponseTemplate {
    ResponseTemplate::new(402).set_body_json(json!({
        "error": {
            "type": "upstream_error",
            "code": "insufficient_balance_error",
            "message": "Synthetic upstream rejection",
            "diagnostic": {
                "stage": "upstream_response",
                "reason": "http_error",
                "upstream_attempted": true,
                "upstream_status": 402,
            }
        }
    }))
}

/// HTTP 状态、文案和付费语义都不能覆盖明确的服务端禁重试信号或替代结构化余额码。
#[test_case::test_case(ResponseTemplate::new(308).insert_header("location","/other/responses"); "old model redirect is never a balance refusal")]
#[test_case::test_case(insufficient_balance().insert_header("x-should-retry", "false"); "provider blocks retries")]
#[test_case::test_case(ResponseTemplate::new(402).set_body_json(json!({"error":{"message":"insufficient_balance_error"}})); "message is not a code")]
#[test_case::test_case(ResponseTemplate::new(402).set_body_json(json!({"error":{"code":"permission_error","message":"denied"}})); "other payment reason")]
#[test_case::test_case(ResponseTemplate::new(403).set_body_json(json!({"error":{"code":"insufficient_balance_error","message":"denied"}})); "wrong status")]
#[test_case::test_case(ResponseTemplate::new(402).set_body_json(json!({"error":{"code":"insufficient_balance_error","diagnostic":{"source":"gateway","upstream_attempted":false}}})); "gateway rejection")]
#[test_case::test_case(ResponseTemplate::new(402).set_body_json(json!({
    "error": {"type": "usage_limit_reached", "code": "insufficient_balance_error"}
})); "conflicting usage limit type")]
#[test_case::test_case(ResponseTemplate::new(402).set_body_json(json!({
    "error": {"type": "permission_error", "code": "insufficient_balance_error"}
})); "conflicting permission type")]
#[test_case::test_case(ResponseTemplate::new(402).set_body_json(json!({
    "detail": {"code": "request_authorization_denied"},
    "error": {"type": "upstream_error", "code": "insufficient_balance_error"}
})); "conflicting authorization detail")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_downshift_stops_on_other_refusals(rejection: ResponseTemplate) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let test = first_turn(&server).await?;
    let denied = responses::mount_response_handler(&server, move |_| rejection.clone()).await;
    let errors = switch_model(&test).await?;
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(denied.single_request().body_json()["model"], OLD);
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

/// 让两种模型共用同一个 Responses 网关；本地压缩与正常回答都发送到 /responses。
fn gateway_config(config: &mut Config, mut provider: ModelProviderInfo) {
    provider.name = "AICodex Gateway Responses".to_string();
    provider.requires_openai_auth = false;
    provider.stream_max_retries = Some(2);
    provider.request_max_retries = Some(2);
    config.model_provider_id = "aicodex_gateway_responses".to_string();
    config.model_provider = provider;
    // 合成的上一轮用量高于新窗口扣除输出预留后的压缩阈值，实际历史仍能完整装入新窗口。
    let mut selected = model_info_with_context_window(SELECTED, 500_000);
    selected.max_output_tokens = Some(128_000);
    config.model_catalog = Some(ModelsResponse {
        models: vec![model_info_with_context_window(OLD, 1_048_576), selected],
    });
    assert!(
        config.features.disable(Feature::TokenBudget).is_ok(),
        "the fixture must use model-backed compaction"
    );
    set_test_compact_prompt(config);
}

async fn first_turn(server: &MockServer) -> Result<TestCodex> {
    let provider = non_openai_model_provider(server);
    let test = test_codex()
        .with_model(OLD)
        .with_pre_build_hook(allow_echo_commands)
        .with_config(move |config| gateway_config(config, provider))
        .build_with_auto_env(server)
        .await?;
    mount_sse_sequence(
        server,
        vec![
            sse(vec![
                ev_exec_command_call("old-tool", "echo BALANCE_TOOL_RESULT"),
                ev_completed_with_tokens("tool-response", 1_000),
            ]),
            sse(vec![
                ev_assistant_message("old-answer", FIRST_REPLY),
                ev_completed_with_tokens("initial", 420_000),
            ]),
        ],
    )
    .await;
    test.submit_turn(ORIGINAL).await?;
    Ok(test)
}

/// 所有压缩尝试共用本轮生命周期，只有最终失败能通知用户。
async fn switch_model(test: &TestCodex) -> Result<Vec<String>> {
    test.codex
        .start_or_steer_turn(disabled_permission_user_turn(
            PENDING,
            test.cwd.path().to_path_buf(),
            SELECTED.to_string(),
        ))
        .await?;
    let mut errors = Vec::new();
    let mut starts = 0;
    wait_for_event(&test.codex, |event| {
        match event {
            EventMsg::ItemStarted(ItemStartedEvent {
                item: TurnItem::ContextCompaction(_),
                ..
            }) => starts += 1,
            EventMsg::Error(err) => errors.push(err.message.clone()),
            _ => {}
        }
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    assert_eq!(starts, 1);
    Ok(errors)
}

/// 只核对真实历史行，避免把压缩检查点中的历史副本计成重复写入。
fn assert_balance_rollout(path: &Path, success: bool) -> Result<()> {
    let mut original_rows = Vec::new();
    let mut checkpoints = 0;
    for line in fs::read_to_string(path)?.lines() {
        match codex_rollout::parse_rollout_line(line)?.item {
            RolloutItem::ResponseItem(row) => {
                original_rows.push(serde_json::to_string(&row.item)?);
            }
            RolloutItem::Compacted(_) => checkpoints += 1,
            _ => {}
        }
    }
    assert_eq!(checkpoints, usize::from(success));
    let history = original_rows.join("\n");
    for text in [ORIGINAL, FIRST_REPLY, PENDING] {
        assert_eq!(history.matches(text).count(), 1, "{text}");
    }
    assert_eq!(history.matches("old-tool").count(), 2);
    assert_eq!(history.matches("BALANCE_TOOL_RESULT").count(), 2);
    assert!(!history.contains("invalid-summary"));
    assert_eq!(history.matches(FINAL_REPLY).count(), usize::from(success));
    Ok(())
}

#[test_case::test_case(TargetReply::Redirect; "target redirect must not forward history")]
#[test_case::test_case(TargetReply::Unavailable; "target 503 must not retry in HTTP client")]
#[test_case::test_case(TargetReply::Tool; "target tool is never executed or recorded")]
#[test_case::test_case(TargetReply::Partial; "incomplete stream cannot overwrite original history")]
#[test_case::test_case(TargetReply::Summary; "target compacts once then answers once")]
#[test_case::test_case(TargetReply::FinalAfterCommentary; "target final summary follows commentary")]
#[test_case::test_case(TargetReply::Commentary; "target commentary is not a summary")]
#[test_case::test_case(TargetReply::PartialAnswer; "target partial answer is not a summary")]
#[test_case::test_case(TargetReply::EmptyFinal; "empty target final must not reuse commentary")]
#[test_case::test_case(TargetReply::IncompleteMessage; "target incomplete message despite completed response")]
#[test_case::test_case(TargetReply::NeedsFollowUp; "target requiring continuation is not a summary")]
#[test_case::test_case(TargetReply::AlsoRejected; "target balance refusal retains history and stops")]
#[test_case::test_case(TargetReply::EmptyCompletion; "empty completion cannot install a stale assistant reply")]
#[test_case::test_case(TargetReply::Overflow; "incompatible target must not trim and retry old messages")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_downshift_after_balance_refusal(target: TargetReply) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let test = first_turn(&server).await?;
    let success = matches!(
        target,
        TargetReply::Summary | TargetReply::FinalAfterCommentary
    );
    // 按实际请求选择响应，记录所有额外尝试，不让固定长度的脚本掩盖多发。
    let log = responses::mount_response_handler(&server, move |request| {
        let body = request.body_json();
        if body["model"] == OLD {
            return insufficient_balance();
        }
        if !body_contains_text(&body["input"].to_string(), SUMMARIZATION_PROMPT) {
            return sse_response(sse(vec![
                ev_assistant_message("new-answer", FINAL_REPLY),
                ev_completed_with_tokens("answer", 48),
            ]));
        }
        match target {
            TargetReply::Summary => sse_response(sse(vec![
                ev_assistant_message("new-summary", SUMMARY_TEXT),
                ev_completed_with_tokens("summary", 24),
            ])),
            TargetReply::FinalAfterCommentary => sse_response(sse(vec![
                phased_message("progress", "working", "commentary", "completed"),
                phased_message("new-summary", SUMMARY_TEXT, "final_answer", "completed"),
                ev_completed("summary"),
            ])),
            TargetReply::Commentary => sse_response(sse(vec![
                phased_message("progress", "invalid-summary", "commentary", "completed"),
                ev_completed("commentary"),
            ])),
            TargetReply::PartialAnswer => sse_response(sse(vec![
                phased_message("progress", "invalid-summary", "partial_answer", "completed"),
                ev_completed("partial-answer"),
            ])),
            TargetReply::EmptyFinal => sse_response(sse(vec![
                phased_message("progress", "invalid-summary", "commentary", "completed"),
                phased_message("final", " ", "final_answer", "completed"),
                ev_completed("empty-final"),
            ])),
            TargetReply::IncompleteMessage => sse_response(sse(vec![
                phased_message("final", "invalid-summary", "final_answer", "incomplete"),
                ev_completed("incomplete-message"),
            ])),
            TargetReply::NeedsFollowUp => sse_response(sse(vec![
                ev_assistant_message("progress", "invalid-summary"),
                json!({"type":"response.completed", "response":{"id":"more", "end_turn":false}}),
            ])),
            TargetReply::Redirect => ResponseTemplate::new(307).insert_header("location", "/other/responses"),
            TargetReply::Unavailable => ResponseTemplate::new(503),
            TargetReply::Tool => sse_response(sse(vec![
                ev_assistant_message("invalid", "invalid-summary"),
                ev_function_call("invalid-summary-tool", "unavailable", "{}"),
                ev_completed("summary-tool"),
            ])),
            TargetReply::Partial => sse_response(sse(vec![
                ev_assistant_message("partial", "invalid-summary"),
                json!({"type":"response.incomplete", "response":{
                    "id":"incomplete", "incomplete_details":{"reason":"max_output_tokens"}
                }}),
            ])),
            TargetReply::Overflow => ResponseTemplate::new(400).set_body_json(json!({
                "error": {"code":"context_length_exceeded","type":"invalid_request_error","message":"over limit"}
            })),
            TargetReply::AlsoRejected => insufficient_balance(),
            TargetReply::EmptyCompletion => sse_response(sse(vec![ev_completed_with_tokens(
                "empty", 24,
            )])),
        }
    })
    .await;
    let before = test.codex.token_usage_info().await.expect("initial usage");
    let errors = switch_model(&test).await?;
    assert_eq!(errors.len(), usize::from(!success), "{errors:?}");
    if target == TargetReply::EmptyCompletion {
        // 无效摘要仍须计费，但下一轮缩窗判定必须使用未替换的历史占用。
        let after = test.codex.token_usage_info().await.expect("charged usage");
        assert_eq!(
            after.total_token_usage.total_tokens,
            before.total_token_usage.total_tokens + 24
        );
        assert_eq!(after.last_token_usage, before.last_token_usage);
        assert_eq!(after.context_tokens, before.context_tokens);
        assert_eq!(after.context_source, before.context_source);
        assert_eq!(after.model_context_window, before.model_context_window);
    }
    let requests = log.requests();
    assert_eq!(requests.len(), if success { 3 } else { 2 });
    for (i, expected_model) in [(0, OLD), (1, SELECTED)] {
        let body = requests[i].body_json();
        assert_eq!(body["model"], expected_model);
        let input = body["input"].to_string();
        assert!(body_contains_text(&input, SUMMARIZATION_PROMPT));
        assert_eq!(
            input.contains("For this compaction request, output only the checkpoint text"),
            i == 0
        );
        assert_eq!(input.matches(ORIGINAL).count(), 1);
        assert_eq!(input.matches(FIRST_REPLY).count(), 1);
        assert!(!input.contains(PENDING));
        assert!(
            requests[i]
                .function_call_output("old-tool")
                .to_string()
                .contains("BALANCE_TOOL_RESULT")
        );
    }
    if success {
        let body = requests[2].body_json();
        assert_eq!(body["model"], SELECTED);
        let input = body["input"].to_string();
        assert!(!body_contains_text(&input, SUMMARIZATION_PROMPT));
        for text in [ORIGINAL, SUMMARY_TEXT, PENDING] {
            assert_eq!(input.matches(text).count(), 1, "{text}");
        }
    }
    test.codex.shutdown_and_wait().await?;
    assert_balance_rollout(
        &test.session_configured.rollout_path.expect("rollout"),
        success,
    )
}

/// 兼容标识变化也能触发移交。这里窗口一样大、用量很小，直连错误不带网关诊断。
#[test_case::test_case(false; "successful checkpoint")]
#[test_case::test_case(true; "turn budget exhausted while settling summary")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn comp_hash_change_accepts_direct_balance_refusal(exhausted: bool) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let provider = non_openai_model_provider(&server);
    let mut builder = test_codex().with_model(OLD).with_config(move |config| {
        gateway_config(config, provider);
        config.model_catalog = Some(ModelsResponse {
            models: vec![
                model_info_with_optional_comp_hash(OLD, Some("first")),
                model_info_with_optional_comp_hash(SELECTED, Some("second")),
            ],
        });
    });
    if exhausted {
        let mut extensions = codex_extension_api::ExtensionRegistryBuilder::new();
        extensions.thread_lifecycle_contributor(Arc::new(
            super::super::rollout_budget::HostAccounting::exhaust_turn_on_report(2),
        ));
        builder = builder.with_extensions(Arc::new(extensions.build()));
    }
    let test = builder.build_with_auto_env(&server).await?;
    let mut replies = vec![
        sse_response(sse(vec![
            ev_assistant_message("original", FIRST_REPLY),
            ev_completed_with_tokens("initial", 100),
        ])),
        ResponseTemplate::new(402).set_body_json(json!({
            "error": {"code": "insufficient_balance_error"}
        })),
        sse_response(sse(vec![
            ev_assistant_message("summary", SUMMARY_TEXT),
            ev_completed_with_tokens("checkpoint", 24),
        ])),
    ];
    if !exhausted {
        replies.push(sse_response(sse(vec![
            ev_assistant_message("answer", FINAL_REPLY),
            ev_completed("done"),
        ])));
    }
    let requests = mount_response_sequence(&server, replies).await;
    test.submit_turn(ORIGINAL).await?;
    let before = test.codex.token_usage_info().await.expect("initial usage");
    let errors = switch_model(&test).await?;
    assert_eq!(errors.len(), usize::from(exhausted), "{errors:?}");
    let requests = requests.requests();
    assert_eq!(requests.len(), if exhausted { 3 } else { 4 });
    for (index, model) in [(1, OLD), (2, SELECTED)] {
        let body = requests[index].body_json();
        assert_eq!(body["model"], model);
        assert!(body_contains_text(&body.to_string(), SUMMARIZATION_PROMPT));
        assert!(!body.to_string().contains(PENDING));
    }
    if exhausted {
        let after = test.codex.token_usage_info().await.expect("charged usage");
        assert_eq!(
            after.total_token_usage.total_tokens,
            before.total_token_usage.total_tokens + 24
        );
        assert_eq!(after.last_token_usage, before.last_token_usage);
    } else {
        let answer = requests[3].body_json();
        assert_eq!(answer["model"], SELECTED);
        assert!(answer["input"].to_string().contains(SUMMARY_TEXT));
        assert!(answer["input"].to_string().contains(PENDING));
    }
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

/// 旧模型先发生传输或断流重试时，后续拒绝不能证明前一次也被拒绝。
#[test_case::test_case(ResponseTemplate::new(503), insufficient_balance(); "transport retry then balance refusal")]
#[test_case::test_case(sse_response(sse(vec![ev_response_created("broken")])), insufficient_balance(); "opened stream then balance refusal")]
#[test_case::test_case(sse_response(sse(vec![ev_response_created("broken")])), ResponseTemplate::new(307).insert_header("location", "/other/responses"); "opened stream then redirect")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_handoff_after_previous_http_retry(
    initial: ResponseTemplate,
    retry: ResponseTemplate,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let test = first_turn(&server).await?;
    let first = std::sync::atomic::AtomicBool::new(true);
    let log = responses::mount_response_handler(&server, move |_| {
        if first.swap(false, std::sync::atomic::Ordering::Relaxed) {
            initial.clone()
        } else {
            retry.clone()
        }
    })
    .await;
    let errors = switch_model(&test).await?;
    assert_eq!(errors.len(), 1);
    let requests = log.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests
            .iter()
            .all(|request| request.body_json()["model"] == OLD)
    );
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

/// 用同一个临时 home 重启并重新压缩，验证实际恢复给模型的历史，而非只检查文件存在。
#[test_case::test_case(true; "completed handoff keeps one summary and the new turn")]
#[test_case::test_case(false; "failed handoff preserves messages and tool evidence")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn balance_handoff_survives_restart(success: bool) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let test = first_turn(&server).await?;
    let mut replies = vec![insufficient_balance()];
    if success {
        replies.push(sse_response(sse(vec![
            ev_assistant_message("checkpoint", SUMMARY_TEXT),
            ev_completed_with_tokens("compacted", 20),
        ])));
        replies.push(sse_response(sse(vec![
            ev_assistant_message("new-answer", FINAL_REPLY),
            ev_completed_with_tokens("answered", 42),
        ])));
    } else {
        replies.push(insufficient_balance());
    }
    mount_response_sequence(&server, replies).await;
    assert_eq!(switch_model(&test).await?.len(), usize::from(!success));

    let provider = non_openai_model_provider(&server);
    let resumed = test_codex()
        .with_model(SELECTED)
        .with_config(move |config| gateway_config(config, provider))
        .restart_with_auto_env(&server, &test)
        .await?;
    let after = mount_sse_once(
        &server,
        sse(vec![
            ev_assistant_message("after-restart", "new checkpoint"),
            ev_completed("resumed"),
        ]),
    )
    .await;
    resumed.codex.submit(Op::Compact).await?;
    assert_compaction_uses_turn_lifecycle_id(&resumed.codex).await;
    let request = after.single_request();
    let input = request.body_json()["input"].to_string();
    for text in [ORIGINAL, PENDING] {
        assert_eq!(input.matches(text).count(), 1, "{text}");
    }
    assert_eq!(input.matches(SUMMARY_TEXT).count(), usize::from(success));
    if success {
        assert_eq!(input.matches(FINAL_REPLY).count(), 1);
    } else {
        assert_eq!(input.matches(FIRST_REPLY).count(), 1);
        assert!(
            request
                .function_call_output("old-tool")
                .to_string()
                .contains("BALANCE_TOOL_RESULT")
        );
    }
    resumed.codex.shutdown_and_wait().await?;
    Ok(())
}
