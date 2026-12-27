//! 使用本地 Responses 服务观察桌面模式下实际的分类请求和审批决定。
use super::*;
use codex_protocol::openai_models::CatalogModel;
use codex_protocol::openai_models::ModelOrigin;
use core_test_support::responses::ev_output_text_delta;
use pretty_assertions::assert_eq;

const FLASH: &str = "deepseek-v4-flash";
const PRO: &str = "deepseek-v4-pro";
const LUNA: &str = "gpt-5.6-luna";

fn select_model(store: &ExtensionData, slug: &str) -> Arc<CatalogModel> {
    let mut model = store
        .get::<ModelInfo>()
        .expect("thread model")
        .as_ref()
        .clone();
    model.slug = slug.to_owned();
    model.input_modalities.clear();
    model.use_responses_lite = false;
    model.default_reasoning_level = None;
    model.supported_reasoning_levels.clear();
    // A live step switch updates the selection, leaving the startup model intact.
    let selected = Arc::new(CatalogModel {
        model: Arc::new(model),
        origin: ModelOrigin::Provider,
    });
    store.insert_arc(Arc::clone(&selected));
    selected
}

async fn fixture(server: &wiremock::MockServer) -> Result<GuardianFailureFixture> {
    let test = test_codex()
        .with_model("gpt-5.5")
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config(|config| {
            config.analytics_enabled = Some(false);
            config.approvals_reviewer = ApprovalsReviewer::AutoReview;
            config.guardian_policy_config = Some(TEST_GUARDIAN_POLICY.to_owned());
        })
        .with_pre_build_hook(|home| {
            std::fs::write(
                home.join("config.toml"),
                "[features.guardianv2.review_scope]\ncomputer_use_only = false\n",
            )
            .expect("test review scope");
        })
        .build_with_auto_env(server)
        .await?;
    let mut config = test.config.clone();
    config.features.enable(Feature::GuardianV2)?;
    config
        .features
        .enable(Feature::GuardianV2DecisionsComparison)?;
    config.model_provider = ModelProviderInfo::create_openai_provider(Some(server.uri()));
    config.service_tier = Some("startup-tier".to_owned());
    let mut builder = ExtensionRegistryBuilder::new();
    super::super::install(
        &mut builder,
        AuthManager::from_auth_for_testing(CodexAuth::from_api_key("test-api-key")),
        Arc::downgrade(&test.thread_manager),
    );
    let registry = builder.build();
    let session_store = ExtensionData::new("session");
    let thread_store = test.codex.thread_extension_data();
    let initial = select_model(thread_store, FLASH);
    thread_store.insert_arc(Arc::clone(&initial.model));
    thread_store.insert(config.clone());
    registry.thread_lifecycle_contributors()[0]
        .on_thread_start(ThreadStartInput {
            config: &config,
            session_source: &SessionSource::Exec,
            persistent_thread_state_available: false,
            environments: &[],
            mcp_resource_client: None,
            extension_metrics: None,
            session_store: &session_store,
            thread_store,
        })
        .await;
    assert!(
        thread_store
            .get::<crate::async_scorer::decisions::DecisionsSampler>()
            .is_none()
    );
    Ok(GuardianFailureFixture {
        test,
        registry,
        session_store,
    })
}

async fn observe(
    fixture: &GuardianFailureFixture,
    turn: &ExtensionData,
    model: &Arc<CatalogModel>,
    service_tier: Option<&str>,
    call_id: &str,
) {
    let thread = &fixture.test.codex;
    fixture.registry.tool_lifecycle_contributors()[0]
        .on_tool_start(ToolStartInput {
            sampling_model: Arc::clone(model),
            sampling_service_tier: service_tier,
            serving_assessment: None,
            guardian_probe: None,
            permissions: Box::pin(async { Some(Default::default()) }),
            session_store: &fixture.session_store,
            thread_store: thread.thread_extension_data(),
            turn_store: turn,
            turn_id: "approval-turn",
            root_turn_id: None,
            call_id,
            originating_item_id: None,
            tool_name: &ToolName::plain("read_file"),
            mcp_tool: None,
            payload: &ToolPayload::Function {
                arguments: json!({"path": format!("{call_id}.md")}).to_string(),
            },
            conversation_history: thread.conversation_history_snapshot().await,
            source: ToolCallSource::Direct,
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desktop_classifier_tracks_tool_model_and_rejects_stale_scores() -> Result<()> {
    skip_if_no_network!(Ok(()));
    // 桌面策略在进程启动时固定。子进程与并行运行的 CLI 兼容性测试隔离。
    if std::env::var_os("AICODEX_GUARDIAN_V2_TEST_CHILD").is_none() {
        let result = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                std::thread::current().name().expect("test name"),
                "--nocapture",
            ])
            .env("AICODEX_GUARDIAN_V2_TEST_CHILD", "1")
            .env("AICODEX_GUARDIAN_FOLLOW_MODEL", "1")
            .output()?;
        let stdout = String::from_utf8_lossy(&result.stdout);
        assert!(
            result.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&result.stderr),
        );
        return Ok(());
    }
    assert!(codex_guardian_reviewer::follow_active_model());
    let server = responses::start_mock_server().await;
    let fixture = fixture(&server).await?;
    let mock = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                ev_assistant_message("first", "low"),
                ev_completed("first"),
            ]),
            // 第一段文本可能是后续解释的开头，只有完整的助手消息才是最终判定。
            responses::sse(vec![
                ev_output_text_delta("low"),
                ev_assistant_message("second", "high"),
                ev_completed("second"),
            ]),
            // 桌面模式也可能通过共享网关请求同名 Luna，仍需验证完整终态。
            responses::sse(vec![
                ev_output_text_delta("low"),
                ev_assistant_message("third", "high"),
                ev_completed("third"),
            ]),
        ],
    )
    .await;
    let store = fixture.test.codex.thread_extension_data();
    let turn = ExtensionData::new("approval-turn");
    turn.insert_arc(store.get::<Config>().expect("captured config"));
    turn.insert(codex_api::ResponseId("response-parent".to_owned()));
    let approval = |model: Arc<CatalogModel>| {
        let registry = &fixture.registry;
        let turn = &turn;
        async move {
            cached_approval_for_model(
                registry,
                store,
                turn,
                model,
                r#"{"tool":"read_file"}"#,
                None,
            )
            .await
        }
    };
    let mut first_model = None;
    for (slug, call_id, risk, tier) in [
        (FLASH, "first", 0.0, None),
        (PRO, "second", 1.0, Some("flex")),
        (LUNA, "third", 1.0, None),
    ] {
        let model = select_model(store, slug);
        assert_eq!(approval(Arc::clone(&model)).await, None);
        let cache =
            ConversationBackend::for_action(store, &turn, &model).expect("classifier cache");
        let mut updates = cache.progress.updates.subscribe();
        observe(&fixture, &turn, &model, tier, call_id).await;
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, updates.changed()).await??;
        let score = cache.progress.inspect(None);
        assert!(
            !store
                .get::<GuardianV2Config>()
                .expect("classifier config")
                .with_classifier_defaults(Some(&model))
                .expect("issuing model defaults")
                .transcript
                .include_images
        );
        assert_eq!(score.action_risk, Some(risk));
        assert!(!score.has_unscored_failure);
        assert_eq!(
            approval(Arc::clone(&model)).await,
            (risk == 0.0).then_some(ReviewDecision::Approved)
        );
        if slug == FLASH {
            // 新旧步骤即使目录字段逐字相同，也不能共用旧快照的评分。
            let captured = store.get::<CatalogModel>().expect("selected model");
            store.insert(captured.as_ref().clone());
            assert_eq!(approval(Arc::clone(&captured)).await, None);
            let replacement = store.get::<CatalogModel>().expect("replacement model");
            assert_eq!(approval(replacement).await, None);
            store.insert_arc(captured);
            assert_eq!(
                approval(Arc::clone(&model)).await,
                Some(ReviewDecision::Approved)
            );
            first_model = Some(model.clone());
        }
        // 先检查低风险评分的可复用范围，再模拟发送失败，避免失效标志掩盖切模缺陷。
        let original = turn.get::<Config>().expect("turn config");
        let mut switched = original.as_ref().clone();
        switched.model_provider_id = "another-provider".to_owned();
        turn.insert(switched);
        assert_eq!(approval(Arc::clone(&model)).await, None);
        if slug == LUNA {
            observe(&fixture, &turn, &model, None, "provider-change").await;
            assert!(cache.progress.inspect(None).has_unscored_failure);
        }
        turn.insert_arc(original);
    }
    // 已换模的线程收到旧工具回调时，不再发起分类。
    let cache = turn
        .get::<ConversationBackend>()
        .expect("selected classifier cache");
    let lag = cache.progress.inspect(None).lag;
    let first_model = first_model.expect("first model");
    observe(&fixture, &turn, &first_model, None, "stale").await;
    assert_eq!(cache.progress.inspect(None).lag, lag + 1);
    assert_stale_action_uses_issuing_policy(&fixture, store, &turn, &first_model).await;
    ConversationBackend::stop(store).await;
    assert_classifier_requests(&mock);
    fixture.test.codex.shutdown_and_wait().await?;
    Ok(())
}

async fn assert_stale_action_uses_issuing_policy(
    fixture: &GuardianFailureFixture,
    store: &ExtensionData,
    turn: &ExtensionData,
    issuing_model: &Arc<CatalogModel>,
) {
    use codex_extension_api::ApprovalDecision;
    use codex_extension_api::ApprovalDecisionInput;
    use codex_extension_api::ExtensionFuture;
    use codex_extension_api::SynchronousApprovalReviewer;
    use codex_protocol::approvals::GuardianReviewReason;

    struct FreshReviewer;

    impl SynchronousApprovalReviewer for FreshReviewer {
        fn review<'a>(
            &'a self,
            reason: GuardianReviewReason,
            _async_approval: Option<ExtensionFuture<'a, CachedApprovalContext>>,
        ) -> ExtensionFuture<'a, Option<ReviewDecision>> {
            assert_eq!(reason, GuardianReviewReason::FreshRequired);
            Box::pin(async { Some(ReviewDecision::denied("fresh review")) })
        }
    }

    // 当前模型禁用 Shell 审查，但发起动作的模型仍要求自动审批。
    let current = store.get::<CatalogModel>().expect("current model");
    let mut current = current.as_ref().clone();
    current.guardian = Some(Default::default());
    store.insert(current);
    let decision = fixture
        .registry
        .decide_approval(&ApprovalDecisionInput {
            sampling_model: Arc::clone(issuing_model),
            serving_assessment: None,
            permissions: Some(&Default::default()),
            approval_id: "stale-approval",
            tool_call_id: Some("first"),
            action: &json!({"tool":"read_file"}),
            thread_id: ThreadId::from_string(store.level_id()).expect("thread id"),
            thread_store: store,
            turn_store: turn,
            category: GuardianScope::Shell,
            approval_policy: codex_protocol::protocol::AskForApproval::OnRequest,
            approvals_reviewer: ApprovalsReviewer::AutoReview,
            require_guardian: false,
            require_fresh_review: false,
            full_access: false,
            metrics: None,
            synchronous_reviewer: &FreshReviewer,
        })
        .await;
    assert_eq!(
        decision,
        Some(ApprovalDecision::Reviewed(ReviewDecision::denied(
            "fresh review"
        )))
    );
}

fn assert_classifier_requests(mock: &responses::ResponseMock) {
    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].header("x-codex-guardian"), None);
    assert_eq!(
        requests[0].header("x-openai-subagent").as_deref(),
        Some("guardian")
    );
    assert_eq!(
        requests[0].header("x-openai-internal-codex-responses-lite"),
        None
    );
    let first = requests[0].body_json();
    let second = requests[1].body_json();
    let third = requests[2].body_json();
    assert_eq!(first["model"], FLASH);
    assert_eq!(second["model"], PRO);
    assert_eq!(third["model"], LUNA);
    assert!(first["service_tier"].is_null());
    assert_eq!(second["service_tier"], "flex");
    assert!(third["service_tier"].is_null());
    assert_ne!(first["prompt_cache_key"], second["prompt_cache_key"]);
    assert!(first["input"].to_string().contains("first.md"));
    assert!(!second["input"].to_string().contains("first.md"));
    for request in [first, second, third] {
        assert_eq!(request["tool_choice"], "none");
        assert!(request["client_metadata"]["parent_response_id"].is_null());
        assert!(
            request["client_metadata"]["ws_request_header_x_openai_internal_codex_responses_lite"]
                .is_null()
        );
        assert!(request["reasoning"]["effort"].is_null());
        assert!(request["reasoning"]["context"].is_null());
        assert!(
            !request["input"]
                .to_string()
                .contains("content_item_metadata")
        );
        assert!(!request["input"].to_string().contains("additional_tools"));
        if request["model"] != LUNA {
            assert!(
                request["input"]
                    .as_array()
                    .expect("input")
                    .iter()
                    .all(|item| item["id"].is_null())
            );
        }
    }
}
