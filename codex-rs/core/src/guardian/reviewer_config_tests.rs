#![cfg(test)]
//! Exercise template selection with the provider catalog and the managed policy changing separately.

use super::active_review_model;
use super::can_reuse_model_scores;
use super::resolve_review_model;
use super::validate_active_model;
use crate::guardian::GuardianReviewContext;
use crate::guardian::review::guardian_review_session_config;
use crate::guardian_review::PreparedGuardianContext;
use crate::guardian_review::ReviewRetrieval;
use crate::session::tests::make_session_and_context_with_auth_and_config_and_rx;
use crate::session::tests::make_session_and_context_with_rx;
use anyhow::Context;
use codex_analytics::GuardianReviewSessionKind;
use codex_config::LoaderOverrides;
use codex_config::loader::load_guardian_policy_snapshot;
use codex_config::test_support::CloudConfigBundleFixture;
use codex_exec_server::LOCAL_FS;
use codex_extension_api::ExtensionData;
use codex_guardian_reviewer::guardian_output_contract_prompt;
use codex_login::CodexAuth;
use codex_models_manager::cache::ModelsCacheEntry;
use codex_models_manager::manager::RefreshStrategy;
use codex_models_manager::manager::StaticModelsManager;
use codex_models_manager::model_info::model_info_from_slug;
use codex_prompts::ResolvedModelMessages;
use codex_protocol::openai_models::CatalogModel;
use codex_protocol::openai_models::ModelOrigin;
use codex_protocol::openai_models::ModelsResponse;
use codex_protocol::openai_models::ReasoningEffort;
use core_test_support::responses;
use core_test_support::skip_if_no_network;
use pretty_assertions::assert_eq;
use std::sync::Arc;

const PARENT: &str = "guardian-parent-a";
const FIRST: &str = "reviewer-A";
const SECOND: &str = "reviewer-B";
const TEMPLATE: &str = "A template\n{{ tenant_policy_config }}\n{{ extra_policy }}";
const ALTERNATE: &str = "B template\n{{ tenant_policy_config }}";
const REPEATED: &str = "Policy: {{ tenant_policy_config }}\nAgain: {{ tenant_policy_config }}";
const HOST: &str = "Host template\n{{ tenant_policy_config }}\n{{ extra_policy }}";
const CACHED_THRESHOLD: u16 = 9_000;

#[tokio::test]
async fn managed_reviewer_uses_live_template_and_independent_policy() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = wiremock::MockServer::start().await;
    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let (mut session, mut turn, _rx) =
        make_session_and_context_with_auth_and_config_and_rx(auth, Vec::new(), |config| {
            config.model_catalog = None;
            config.model_provider.base_url = None;
        })
        .await;
    // Route the catalog transport to the mock while retaining the native turn's provider.
    let mut provider = turn.config.model_provider.clone();
    provider.base_url = Some(format!("{}/backend-api/codex", server.uri()));
    let catalog_home = tempfile::tempdir()?;
    let manager = crate::test_support::models_manager_with_provider(
        catalog_home.path().to_path_buf(),
        Arc::clone(&session.services.auth_manager),
        provider,
    );
    Arc::get_mut(&mut session)
        .context("unshared parent session")?
        .services
        .models_manager = Arc::clone(&manager);
    let preferred = turn.provider.approval_review_preferred_model();
    let model_override = |slug: &str| (slug != preferred).then(|| slug.to_owned());
    let mut assigned_key = None;
    for (selected, live, template, expected) in [
        (FIRST, FIRST, Some(TEMPLATE), Some(TEMPLATE)),
        (SECOND, SECOND, Some(ALTERNATE), Some(ALTERNATE)),
        (preferred, preferred, Some(TEMPLATE), Some(TEMPLATE)),
        (FIRST, FIRST, None, None),
        (
            FIRST,
            FIRST,
            Some("Missing tenant {{ extra_policy }}"),
            None,
        ),
        (FIRST, FIRST, Some(REPEATED), Some(REPEATED)),
        (FIRST, preferred, Some(TEMPLATE), None),
    ] {
        let mut parent = model_info_from_slug(PARENT);
        parent.auto_review_model_override = model_override(selected);
        let captured = Arc::new(CatalogModel {
            model: Arc::new(parent.clone()),
            origin: ModelOrigin::Provider,
        });
        parent.auto_review_model_override = model_override(live);
        let mut reviewer = model_info_from_slug(selected);
        reviewer.model_messages = Some(serde_json::from_value(serde_json::json!({
            "instructions_template": "Reviewer instructions.",
            "auto_review": {"policy_template": template, "policy": "Catalog policy."}
        }))?);
        let mut models = vec![parent, reviewer];
        if selected != preferred {
            models.push(model_info_from_slug(preferred));
        }
        let catalog = ModelsResponse { models };
        responses::mount_models_once(&server, catalog.clone()).await;
        manager
            .list_models(RefreshStrategy::Online, turn.config.http_client_factory())
            .await;
        if selected == SECOND {
            // A cache-only read can leave model selection on an older snapshot while
            // the authenticated response has a new template and no threshold.
            let path = catalog_home.path().join("models_cache.json");
            let mut cache: ModelsCacheEntry = serde_json::from_slice(&std::fs::read(&path)?)?;
            let cached = cache
                .models
                .iter_mut()
                .find(|model| model.slug == SECOND)
                .and_then(|model| model.model_messages.as_mut())
                .and_then(|messages| messages.auto_review.as_mut())
                .context("cached reviewer messages")?;
            cached.policy_template = Some(TEMPLATE.into());
            cached.deny_threshold_basis_points = Some(CACHED_THRESHOLD);
            std::fs::write(&path, serde_json::to_vec(&cache)?)?;
            let selected_models = manager
                .model_catalog_with_origins(
                    RefreshStrategy::Offline,
                    turn.config.http_client_factory(),
                )
                .await;
            let selected_model = selected_models
                .iter()
                .find(|model| model.slug == SECOND)
                .context("cached reviewer")?;
            assert_eq!(
                ResolvedModelMessages::from_model(selected_model)
                    .auto_review()
                    .deny_threshold_basis_points,
                Some(CACHED_THRESHOLD)
            );
        }
        assert_eq!(
            manager.refreshed_model_catalog().as_deref(),
            Some(catalog.models.as_slice())
        );
        for (policy, host) in [
            ("Original policy.", None),
            ("Revised policy.", None),
            ("Revised policy.", Some(HOST)),
        ] {
            let config = &mut Arc::get_mut(&mut turn)
                .context("unshared parent turn")?
                .config;
            let loader = CloudConfigBundleFixture::loader_with_enterprise_requirement(format!(
                "guardian_policy_config = {policy:?}\nguardian_extra_policy = 'Workspace rules.'"
            ));
            let snapshot = load_guardian_policy_snapshot(
                LOCAL_FS.as_ref(),
                config.codex_home.as_path(),
                &LoaderOverrides::without_managed_config_for_tests(),
                &loader,
                config.guardian_policy_revision + 1,
            )
            .await?;
            let config = Arc::make_mut(config);
            config.apply_guardian_policy(&snapshot)?;
            config.guardian_policy_template = host.map(str::to_owned);
            let mut context = GuardianReviewContext::from(&turn);
            context.model_info = Arc::clone(&captured);
            let review = guardian_review_session_config(
                &session,
                &context,
                ReviewRetrieval::ConversationHistory,
            )
            .await?;
            let prepared = PreparedGuardianContext::prepare(
                Arc::clone(&session),
                context,
                review.spawn_config,
                review.reviewer_header_model,
                &session.clone_history().await,
                &review.node_repl_policy,
                /*uses_root_evidence*/ false,
            )
            .await?;
            let (options, _) = prepared
                .thread_options(GuardianReviewSessionKind::TrunkNew, /*snapshot*/ None)
                .await;
            let headers = options
                .thread_extension_init
                .get::<crate::CodexResponsesHeaders>()
                .context("reviewer headers")?;
            // Desktop policy keeps the issuing model. A different managed reviewer
            // cannot contribute its template or qualify that model for special headers.
            let follows_parent = codex_guardian_reviewer::follow_active_model();
            assert_eq!(
                headers.model,
                if !follows_parent && selected == live {
                    selected
                } else {
                    preferred
                }
            );
            assert_eq!(
                options.config.model.as_deref(),
                Some(if follows_parent { PARENT } else { selected })
            );
            assert_eq!(options.config.guardian_policy_template.as_deref(), host);
            let prompt = options.config.base_instructions.context("review prompt")?;
            let rendered = host
                .or(expected.filter(|_| !follows_parent))
                .unwrap_or_else(|| {
                    ResolvedModelMessages::bundled()
                        .auto_review()
                        .policy_template
                })
                .trim_end()
                .replace("{{ tenant_policy_config }}", policy)
                .replace("{{ extra_policy }}", "Workspace rules.");
            assert!(prompt.starts_with(&rendered));
            if selected == SECOND {
                assert!(prompt.contains(&guardian_output_contract_prompt(
                    /*deny_threshold_basis_points*/ None
                )));
            }
            if !follows_parent && host.is_some() && selected == FIRST {
                // Identical host instructions must not reuse a client with obsolete headers.
                let key = prepared.reuse_key(/*previous*/ None);
                if selected == live {
                    assigned_key = Some(key);
                } else {
                    assert_ne!(key, assigned_key.take().context("assigned reviewer")?);
                }
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn active_review_keeps_issuing_step_even_when_preferred_model_is_available() {
    let (mut session, turn, _rx) = make_session_and_context_with_rx().await;
    let mut preferred = turn.model_info().model.as_ref().clone();
    preferred.slug = turn.provider.approval_review_preferred_model().to_owned();
    preferred.supported_in_api = true;
    Arc::get_mut(&mut session)
        .expect("unique session")
        .services
        .models_manager = Arc::new(StaticModelsManager::new(
        None,
        ModelsResponse {
            models: vec![preferred],
        },
        ModelOrigin::ExplicitConfig,
    ));
    let mut context = GuardianReviewContext::from(&turn);
    for (slug, origin) in [
        ("deepseek-v4-pro", ModelOrigin::Provider),
        ("gpt-5.5", ModelOrigin::Bundled),
        ("local-alias", ModelOrigin::Synthetic),
        ("custom", ModelOrigin::ExplicitConfig),
    ] {
        let active = Arc::make_mut(&mut context.model_info);
        active.slug = slug.to_owned();
        active.origin = origin;
        active.supported_reasoning_levels.clear();
        active.auto_review_model_override = Some("other-reviewer".to_owned());
        context.reasoning_effort = Some(ReasoningEffort::High);
        let (reviewer, model) = active_review_model(&session, &context).await;
        assert_eq!(reviewer.model, slug);
        assert_eq!(reviewer.reasoning_effort, Some(ReasoningEffort::High));
        assert!(reviewer.catalog_contains_auto_review);
        assert_eq!(reviewer.model_override.as_deref(), Some(slug));
        assert!(Arc::ptr_eq(&model, &context.model_info));
    }
}

#[tokio::test]
async fn resolve_review_model_respects_host_mode_and_never_reuses_other_model_scores()
-> anyhow::Result<()> {
    let (session, turn, _rx) = make_session_and_context_with_rx().await;
    let mut context = GuardianReviewContext::from(&turn);
    assert!(Arc::ptr_eq(turn.model_info(), &context.model_info));
    let store = ExtensionData::new("test-thread");
    assert!(!can_reuse_model_scores(&store, &context));
    // 另一轮或另一提供方可以发布同名、同参数的模型，不能凭结构相等复用审批。
    store.insert(context.model_info.as_ref().clone());
    assert!(!can_reuse_model_scores(&store, &context));
    store.insert_arc(Arc::clone(&context.model_info));
    assert!(can_reuse_model_scores(&store, &context));
    let active = Arc::make_mut(&mut context.model_info);
    active.slug = "deepseek-v4-flash".to_owned();
    active.auto_review_model_override = Some("codex-auto-review".to_owned());
    assert!(!can_reuse_model_scores(&store, &context));
    let (reviewer, model) = resolve_review_model(&session, &context).await?;
    // 由独立测试进程分别验证桌面和默认模式，避免在并行单测中修改环境。
    if std::env::var_os("AICODEX_GUARDIAN_FOLLOW_MODEL").as_deref()
        == Some(std::ffi::OsStr::new("1"))
    {
        assert_eq!(reviewer.model, "deepseek-v4-flash");
        assert!(Arc::ptr_eq(&model, &context.model_info));
    } else {
        assert_eq!(reviewer.model, "codex-auto-review");
    }
    Ok(())
}

#[test]
fn active_model_rejects_empty_or_conflicting_managed_routes() {
    assert!(validate_active_model(" ", None).is_err());
    assert!(validate_active_model("deepseek", Some("codex-auto-review")).is_err());
    assert!(validate_active_model("deepseek", Some("deepseek")).is_ok());
    assert!(validate_active_model("deepseek", None).is_ok());
}
