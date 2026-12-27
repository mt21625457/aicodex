//! Resolves reviewer models and adds policy context and live network state to reviewer configuration.
//! Both prewarming and reviews finish this setup before context preparation and reuse checks.
//! Inherited routing refreshes a missing default reviewer once per parent session.
//! Refresh work survives cancelled waiters and precedes checkpoint compatibility decisions.
//! Both review paths use the host's Guardian catalog when the host selects a provider.

use crate::guardian_review::ReviewRetrieval;
use codex_protocol::openai_models::CatalogModel;
use std::borrow::Cow;
use std::sync::Arc;

use codex_extension_api::ExtensionData;
use codex_features::Feature;
use codex_guardian_reviewer::follow_active_model;
use codex_guardian_reviewer::reviewer_instructions;
use codex_http_client::HttpClientFactory;
use codex_login::AuthManager;
use codex_model_provider::ProviderAuthContext;
use codex_models_manager::ModelsManagerConfig;
use codex_models_manager::manager::ModelsManager;
use codex_models_manager::manager::RefreshStrategy;
use codex_models_manager::model_info::with_config_overrides;
use codex_prompts::ResolvedModelMessages;
use codex_protocol::models::BaseInstructionsProvenance;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ReasoningEffort;
use futures::FutureExt;
use futures::future::BoxFuture;
use futures::future::Shared;
use tokio_util::task::AbortOnDropHandle;

use crate::config::Config;
use crate::config::NetworkProxySpec;
use crate::context::ContextualUserFragment;
use crate::context::GuardianConversationHistory;

struct GuardianModelCatalogRefresh(Shared<BoxFuture<'static, ()>>);

enum GuardianCatalogLookup {
    InitializeIfNeeded,
    UseAvailable,
}

/// Adds the captured model, policy prompt and live network rules before reuse selection.
#[allow(clippy::too_many_arguments)]
pub fn build_guardian_review_session_config(
    mut guardian_config: Config,
    live_network_config: Option<codex_network_proxy::NetworkProxyConfig>,
    active_model: &str,
    reasoning_effort: Option<codex_protocol::openai_models::ReasoningEffort>,
    reasoning_summary: codex_protocol::config_types::ReasoningSummary,
    personality: Option<codex_protocol::config_types::Personality>,
    model_messages: ResolvedModelMessages<'_>,
    deny_threshold_basis_points: Option<u16>,
    retrieval: ReviewRetrieval,
    managed_reviewer: Option<&ModelInfo>,
) -> anyhow::Result<Config> {
    guardian_config.model = Some(active_model.to_owned());
    guardian_config.model_reasoning_effort = reasoning_effort;
    guardian_config.model_reasoning_summary = Some(reasoning_summary);
    guardian_config.personality = personality;
    // Managed rules need a template with policy slots unless the host supplies its own.
    let policy_template = match guardian_config.guardian_policy_template.as_deref() {
        Some(template) => template,
        None if let Some(template) = managed_reviewer
            .map(ResolvedModelMessages::from_model)
            .map(|messages| messages.auto_review().policy_template)
            .filter(|template| template.contains("{{ tenant_policy_config }}")) =>
        {
            template
        }
        None if guardian_config.requires_trusted_guardian_template() => {
            ResolvedModelMessages::bundled()
                .auto_review()
                .policy_template
        }
        None => model_messages.auto_review().policy_template,
    };
    let retrieval_guidance = match &retrieval {
        ReviewRetrieval::ConversationHistory
            if guardian_config
                .features
                .enabled(Feature::GuardianConversationHistoryTools)
                && guardian_config.features.enabled(Feature::Apps) =>
        {
            GuardianConversationHistory {
                prompt: guardian_config
                    .guardian_conversation_history_prompt
                    .as_deref(),
            }
            .render()
            .into_text()
            .map(Cow::Owned)
        }
        ReviewRetrieval::ConversationHistory => None,
        ReviewRetrieval::Extension(prompt) | ReviewRetrieval::PersistentShadow(prompt) => {
            Some(Cow::Borrowed(prompt.as_ref()))
        }
    };
    let output_contract = match &retrieval {
        ReviewRetrieval::PersistentShadow(_) => {
            codex_guardian_reviewer::tool_assessment_prompt(deny_threshold_basis_points)
        }
        ReviewRetrieval::ConversationHistory | ReviewRetrieval::Extension(_) => {
            codex_guardian_reviewer::guardian_output_contract_prompt(deny_threshold_basis_points)
        }
    };
    let instructions = reviewer_instructions(
        guardian_config.guardian_transcript_mode,
        guardian_config.resolve_guardian_policy(model_messages),
        guardian_config.guardian_extra_policy.as_deref(),
        policy_template,
        &output_contract,
        retrieval_guidance.as_deref(),
    );
    guardian_config.base_instructions = Some(instructions);
    guardian_config.base_instructions_provenance = Some(BaseInstructionsProvenance::Custom);
    if let Some(live_network_config) = live_network_config
        && guardian_config.permissions.network.is_some()
    {
        let network_constraints = guardian_config
            .config_layer_stack
            .requirements()
            .network
            .as_ref()
            .map(|network| network.value.clone());
        guardian_config.permissions.network = Some(NetworkProxySpec::from_config_and_constraints(
            live_network_config,
            network_constraints,
            guardian_config.permissions.permission_profile(),
        )?);
    }
    Ok(guardian_config)
}

/// 动作可能跨步骤存活。线程评分只适用于同一个模型快照，专用路由另由同步审批核对。
pub(super) fn can_reuse_model_scores(
    store: &ExtensionData,
    context: &super::GuardianReviewContext,
) -> bool {
    context.turn().config.guardian_model_provider.is_none()
        && !context.model_info.slug.trim().is_empty()
        && store.is_current(&context.model_info)
}

/// 两条审批路径都从触发动作的模型快照取值。受管专用路由必须保留，发生冲突时阻断审查。
fn reviewer_inference(
    config: &Config,
    store: &ExtensionData,
    active: &ModelInfo,
) -> anyhow::Result<Option<(Arc<super::GuardianInferenceContext>, &'static str)>> {
    let inference = super::GuardianInferenceContext::for_config(config, store)?.map(|route| {
        let preferred = route.provider.approval_review_preferred_model();
        (route, preferred)
    });
    if follow_active_model() {
        let required = inference.as_ref().map(|(_, preferred)| *preferred);
        validate_active_model(&active.slug, required)?;
    }
    Ok(inference)
}

fn validate_active_model(active: &str, required: Option<&str>) -> anyhow::Result<()> {
    anyhow::ensure!(
        !active.trim().is_empty(),
        "Guardian requires an active model"
    );
    if let Some(required) = required {
        anyhow::ensure!(
            required == active,
            "host-selected Guardian model {required:?} conflicts with active model {active:?}"
        );
    }
    Ok(())
}

/// 桌面审批使用发起动作的完整模型和策略元数据。目录只供现有审计字段使用，
/// 不触发在线刷新，也不通过别名、首选审批模型或 auto_review_model_override 重新选模。
async fn active_review_model(
    session: &crate::session::session::Session,
    context: &super::GuardianReviewContext,
) -> (codex_guardian_reviewer::ReviewModel, Arc<CatalogModel>) {
    let turn = context.turn();
    let active = &context.model_info;
    let preferred = turn.provider.approval_review_preferred_model();
    let catalog = eligible_review_models(
        session.services.models_manager.as_ref(),
        turn.config.http_client_factory(),
        Some(&active.slug),
    )
    .await;
    let fallback_effort = context
        .reasoning_effort
        .as_ref()
        .or(active.default_reasoning_level.as_ref())
        .cloned();
    let review_model = codex_guardian_reviewer::ReviewModel {
        model: active.slug.clone(),
        reasoning_effort: codex_guardian_reviewer::preferred_reasoning_effort(
            active,
            fallback_effort,
        ),
        default_review_model_id: preferred.to_owned(),
        catalog_contains_auto_review: catalog.iter().any(|entry| entry.slug == preferred),
        model_overridden: true,
        model_override: Some(active.slug.clone()),
    };
    (review_model, Arc::clone(active))
}

/// Only a live first-party assignment can supply a managed reviewer's metadata.
/// The header follows the assignment even when the host or bundled template wins.
pub(super) fn managed_reviewer(
    context: &super::GuardianReviewContext,
    manager: &dyn ModelsManager,
    selected: &CatalogModel,
) -> Option<ModelInfo> {
    use codex_config::RequirementSource;
    use codex_model_provider::provider_uses_first_party_auth_path;
    use codex_model_provider_info::OPENAI_PROVIDER_ID;
    use codex_protocol::openai_models::ModelOrigin;

    let turn = context.turn();
    let config = &turn.config;
    let parent = &context.model_info;
    let provider = turn.provider.info();
    if config.guardian_model_provider.is_some()
        || !matches!(
            config
                .config_layer_stack
                .requirements()
                .guardian_policy_config_source,
            Some(RequirementSource::EnterpriseManaged { .. })
        )
        || config.managed_guardian_policy()? != config.guardian_policy_config.as_deref()?
        || config.model_provider_id != OPENAI_PROVIDER_ID
        || !provider.is_openai()
        || !provider_uses_first_party_auth_path(provider)
        || provider.base_url.is_some()
        || provider.model_catalog_url.is_some()
        || config.model_catalog.is_some()
        || parent.origin != ModelOrigin::Provider
        || selected.origin != ModelOrigin::Provider
        || !manager
            .auth_manager()
            .is_some_and(AuthManager::current_auth_uses_codex_backend)
    {
        return None;
    }
    // Provider metadata can come from disk. Verify the assignment and read the
    // exact reviewer's template from one response for the current credentials.
    let catalog = manager.refreshed_model_catalog()?;
    let live_parent = catalog.iter().find(|entry| entry.slug == parent.slug)?;
    let assigned = live_parent
        .auto_review_model_override
        .as_deref()
        .unwrap_or_else(|| turn.provider.approval_review_preferred_model());
    if live_parent.auto_review_model_override != parent.auto_review_model_override
        || assigned != selected.slug
    {
        return None;
    }
    catalog
        .iter()
        .filter(|entry| entry.slug == selected.slug)
        .min_by_key(|entry| entry.priority)
        .cloned()
}

#[cfg(test)]
#[path = "reviewer_config_tests.rs"]
mod tests;

/// Resolves the reviewer from its inference provider's catalog.
/// Inherited routing retries a missing default once before falling back to the parent;
/// host-selected routing keeps its provider's preferred model on a catalog miss.
pub(crate) async fn resolve_review_model(
    session: &crate::session::session::Session,
    context: &super::GuardianReviewContext,
) -> anyhow::Result<(codex_guardian_reviewer::ReviewModel, Arc<CatalogModel>)> {
    let turn = context.turn();
    if let Some((inference, preferred)) = reviewer_inference(
        &turn.config,
        &session.services.thread_extension_data,
        &context.model_info,
    )? {
        return Ok(resolve_explicit_guardian_reviewer(
            &inference,
            preferred,
            GuardianCatalogLookup::InitializeIfNeeded,
        )
        .await);
    }
    if follow_active_model() {
        return Ok(active_review_model(session, context).await);
    }
    // Check before resolving: a refresh that finishes during the lookup still
    // requires a reread, but later calls only need one catalog resolution.
    let refresh_completed = session
        .services
        .session_extension_data
        .get::<GuardianModelCatalogRefresh>()
        .is_some_and(|refresh| refresh.0.peek().is_some());
    let resolved = resolve_review_model_from_catalog(session, context).await;
    let (review_model, _) = &resolved;
    if !refresh_completed
        && review_model.default_review_model_id == "codex-auto-review"
        && !review_model.model_overridden
        && !review_model.catalog_contains_auto_review
        && turn.config.model_catalog.is_none()
        && turn.provider.info().model_catalog_url.is_none()
        && !super::is_basic_session_source(&turn.session_source)
    {
        // The session retains the task through waiter cancellation. Dropping the
        // session aborts unfinished work; a failed fetch still completes the attempt.
        let refresh = session.services.session_extension_data.get_or_init(|| {
            let manager = Arc::clone(&session.services.models_manager);
            let http_client_factory = turn.config.http_client_factory();
            let task = AbortOnDropHandle::new(tokio::spawn(async move {
                manager
                    .list_models(RefreshStrategy::Online, http_client_factory)
                    .await;
            }));
            GuardianModelCatalogRefresh(
                async move {
                    let _ = task.await;
                }
                .boxed()
                .shared(),
            )
        });
        refresh.0.clone().await;
        return Ok(resolve_review_model_from_catalog(session, context).await);
    }
    Ok(resolved)
}

async fn resolve_review_model_from_catalog(
    session: &crate::session::session::Session,
    context: &super::GuardianReviewContext,
) -> (codex_guardian_reviewer::ReviewModel, Arc<CatalogModel>) {
    let turn = context.turn();
    let (review_model, model_info) = resolve_catalog_review_model(
        session.services.models_manager.as_ref(),
        &turn.config,
        &context.model_info,
        context.reasoning_effort.as_ref(),
        turn.provider.approval_review_preferred_model(),
    )
    .await;
    (
        review_model,
        model_info.map_or_else(|| Arc::clone(&context.model_info), Arc::new),
    )
}

/// Resolves async classification policy against the catalog used for Guardian requests.
pub async fn guardian_policy_model(
    thread: &crate::CodexThread,
    config: &Config,
    parent_model: Arc<ModelInfo>,
) -> anyhow::Result<Arc<ModelInfo>> {
    let thread_store = thread.thread_extension_data();
    if let Some((inference, preferred)) = reviewer_inference(config, thread_store, &parent_model)? {
        let (_, model) = resolve_explicit_guardian_reviewer(
            &inference,
            preferred,
            GuardianCatalogLookup::UseAvailable,
        )
        .await;
        return Ok(Arc::clone(&model.model));
    }
    if follow_active_model() {
        return Ok(parent_model);
    }
    #[expect(clippy::expect_used, reason = "Required thread startup invariant")]
    let auth = thread_store
        .get::<ProviderAuthContext>()
        .expect("Core installs provider auth before starting Guardian");
    let provider = auth.model_provider(config.model_provider.clone());
    let (_, model_info) = resolve_catalog_review_model(
        thread.session.services.models_manager.as_ref(),
        config,
        &parent_model,
        config.model_reasoning_effort.as_ref(),
        provider.approval_review_preferred_model(),
    )
    .await;
    Ok(model_info.map_or(parent_model, |model| model.model))
}

async fn resolve_explicit_guardian_reviewer(
    inference: &super::GuardianInferenceContext,
    preferred: &str,
    lookup: GuardianCatalogLookup,
) -> (codex_guardian_reviewer::ReviewModel, Arc<CatalogModel>) {
    let catalog = &inference.models_manager;
    let http_client_factory = inference.http_client_factory.clone();
    let model_config = ModelsManagerConfig::default();
    // Async scoring uses the available metadata while its background retry runs.
    if matches!(lookup, GuardianCatalogLookup::InitializeIfNeeded) {
        catalog
            .ensure_initialized(http_client_factory.clone())
            .await;
    }
    let eligible = eligible_review_models(
        catalog.as_ref(),
        http_client_factory,
        /*model_override*/ None,
    )
    .await;
    let reviewer = codex_guardian_reviewer::select_catalog_reviewer(eligible, preferred);
    let catalog_contains_auto_review = reviewer.is_some();
    let model_info = match reviewer {
        Some(entry) => with_reviewer_config_overrides(entry, &model_config),
        None => catalog.get_model_info(preferred, &model_config).await,
    };
    // An advertised reviewer gets an explicit "none" when it has no default effort.
    let fallback_effort = model_info
        .default_reasoning_level
        .clone()
        .or_else(|| catalog_contains_auto_review.then_some(ReasoningEffort::None));
    let reasoning_effort =
        codex_guardian_reviewer::preferred_reasoning_effort(&model_info, fallback_effort);
    let review_model = codex_guardian_reviewer::ReviewModel {
        model: preferred.to_owned(),
        reasoning_effort,
        default_review_model_id: preferred.to_owned(),
        catalog_contains_auto_review,
        model_overridden: false,
        model_override: None,
    };
    (review_model, Arc::new(model_info))
}

async fn resolve_catalog_review_model(
    models_manager: &dyn ModelsManager,
    config: &Config,
    parent_model: &ModelInfo,
    reasoning_effort: Option<&ReasoningEffort>,
    default_review_model_id: &str,
) -> (codex_guardian_reviewer::ReviewModel, Option<CatalogModel>) {
    let catalog = eligible_review_models(
        models_manager,
        config.http_client_factory(),
        parent_model.auto_review_model_override.as_deref(),
    )
    .await;
    let (review_model, reviewer) = codex_guardian_reviewer::select_review_model(
        parent_model,
        reasoning_effort,
        default_review_model_id,
        catalog,
    );
    let guardian_model_info = if review_model.model_overridden {
        // Explicit names can resolve through aliases or synthetic metadata.
        Some(
            models_manager
                .get_model_info(&review_model.model, &config.to_models_manager_config())
                .await,
        )
    } else {
        reviewer
            .map(|entry| with_reviewer_config_overrides(entry, &config.to_models_manager_config()))
    };
    (review_model, guardian_model_info)
}

fn with_reviewer_config_overrides(
    entry: CatalogModel,
    config: &ModelsManagerConfig,
) -> CatalogModel {
    CatalogModel {
        model: with_config_overrides(Arc::unwrap_or_clone(entry.model), config).into(),
        origin: entry.origin,
    }
}

/// Preserve provider eligibility while selecting from the latest in-memory catalog.
async fn eligible_review_models(
    models_manager: &dyn ModelsManager,
    http_client_factory: HttpClientFactory,
    model_override: Option<&str>,
) -> Vec<CatalogModel> {
    // Keep a successful refresh even if writing it to the disk cache failed.
    let mut catalog = models_manager
        .model_catalog_with_origins(RefreshStrategy::InMemory, http_client_factory)
        .await;
    let uses_codex_backend = models_manager
        .auth_manager()
        .is_some_and(AuthManager::current_auth_uses_codex_backend);
    catalog.retain(|entry| {
        (uses_codex_backend || entry.supported_in_api)
            && (model_override.is_some()
                || matches!(
                    entry.origin,
                    codex_models_manager::ModelOrigin::Provider
                        | codex_models_manager::ModelOrigin::ExplicitConfig
                ))
    });
    catalog
}
