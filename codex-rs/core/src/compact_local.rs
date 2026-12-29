//! 本地摘要使用普通 Responses 流。旧模型与所选模型共用压缩生命周期、请求身份和超时预算，
//! 但各自从同一份历史快照构建提示、工具和传输状态。
use super::*;
use crate::client::GatewayBinding;
use crate::client::ResponsesTurnState;
use crate::client_common::SamplingStream;
use crate::compaction_watchdog::CompactionWatchdog;
use crate::hook_runtime::sampling::SamplingRequest;
use codex_login::AuthOwner;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::openai_models::InputModality;

/// 只有切换模型的轮前压缩区分首次请求和接手请求，其余压缩沿用原策略。
#[derive(Clone, Copy)]
pub(super) enum Attempt<'a> {
    Regular(CompactionPhase),
    Previous(Option<&'a AuthOwner>),
    Selected(Option<&'a AuthOwner>, GatewayBinding),
}

impl Attempt<'_> {
    pub(super) fn phase(self) -> CompactionPhase {
        match self {
            Self::Regular(phase) => phase,
            Self::Previous(_) | Self::Selected(..) => CompactionPhase::PreTurn,
        }
    }
}

pub(super) struct Summary {
    pub(super) response: CompactionResponse,
    pub(super) history: ContextManager,
    pub(super) retained_reasoning: Vec<ResponseItemEnvelope>,
    pub(super) input_goal_ids: HashSet<ResponseItemId>,
    pub(super) model_hash: Option<String>,
}

enum Generation {
    Ready(Box<Summary>),
    Refused(Box<CodexErr>, GatewayBinding),
}

/// 同一轮、同一提供方下的显式模型切换才可移交。手动压缩和常规模型请求不经过该分支。
fn can_switch(
    previous: &StepContext,
    selected: &StepContext,
    metadata: CompactionTurnMetadata,
) -> bool {
    matches!(metadata.trigger(), CompactionTrigger::Auto)
        && matches!(metadata.phase(), CompactionPhase::PreTurn)
        && matches!(
            metadata.reason(),
            CompactionReason::ModelDownshift | CompactionReason::CompHashChanged
        )
        && previous.settings.model_info.slug != selected.settings.model_info.slug
        && previous.turn.sub_id == selected.turn.sub_id
        && Arc::ptr_eq(&previous.turn.provider, &selected.turn.provider)
}

/// 默认的模型投影会把不可见的媒体替换成占位符。移交前检查原始消息和工具结果，
/// 防止摘要在看不到原始证据的情况下覆盖当前上下文。
pub(super) fn supports_history<'a>(
    mut items: impl Iterator<Item = &'a ResponseItem>,
    modalities: &[InputModality],
) -> bool {
    let images = modalities.contains(&InputModality::Image);
    let audio = modalities.contains(&InputModality::Audio);
    items.all(|item| {
        if !audio && item.audio_parts().next().is_some() {
            return false;
        }
        images
            || match item {
                ResponseItem::Message { content, .. } => !content
                    .iter()
                    .any(|part| matches!(part, ContentItem::InputImage { .. })),
                ResponseItem::FunctionCallOutput { output, .. }
                | ResponseItem::CustomToolCallOutput { output, .. } => {
                    !output.content_items().is_some_and(|parts| {
                        parts.iter().any(|part| {
                            matches!(part, FunctionCallOutputContentItem::InputImage { .. })
                        })
                    })
                }
                ResponseItem::ImageGenerationCall { result, .. } => result.is_empty(),
                _ => true,
            }
    })
}

/// 只在旧模型尚未返回流时移交一次。重新检查取消、预算和账号代次，禁止把旧历史交给新账号。
pub(super) async fn generate(
    sess: &Arc<Session>,
    previous: &Arc<StepContext>,
    selected: &Arc<StepContext>,
    metadata: CompactionTurnMetadata,
) -> CodexResult<Summary> {
    let mut request = SamplingRequest::new(codex_hooks::SamplingKind::ForegroundCompaction);
    let mut watchdog = CompactionWatchdog::new();
    let switch = can_switch(previous, selected, metadata);
    let owner =
        switch.then(|| codex_model_provider::request_auth_owner(previous.turn.provider.as_ref()));
    let attempt = if let Some(owner) = &owner {
        Attempt::Previous(owner.as_ref())
    } else {
        Attempt::Regular(metadata.phase())
    };
    let history = sess.clone_history().await;
    let original = switch.then(|| history.clone());
    let (rejection, binding) = match generate_for_model(
        sess,
        previous,
        metadata,
        history,
        attempt,
        &mut request,
        &mut watchdog,
    )
    .await?
    {
        Generation::Ready(summary) => return Ok(*summary),
        Generation::Refused(error, binding) => (*error, binding),
    };
    let (Some(history), Some(owner)) = (original, owner) else {
        return Err(rejection);
    };
    if selected.turn_cancellation.is_cancelled() || previous.turn_cancellation.is_cancelled() {
        return Err(CodexErr::TurnAborted);
    }
    if !sess.inline_compaction_allowed(&selected.turn)?
        || !supports_history(
            history.raw_items(),
            &selected.settings.model_info.input_modalities,
        )
        || owner != codex_model_provider::request_auth_owner(selected.turn.provider.as_ref())
        || owner.as_ref().is_some_and(|owner| !owner.is_current())
    {
        return Err(rejection);
    }
    watchdog.admit_retry(std::time::Duration::ZERO)?;
    sess.set_last_known_step_context(selected).await;
    let result = generate_for_model(
        sess,
        selected,
        metadata,
        history,
        Attempt::Selected(owner.as_ref(), binding),
        &mut request,
        &mut watchdog,
    )
    .await;
    crate::compact_model_fallback::record_model_fallback(
        &selected.session_telemetry,
        &previous.settings.model_info.slug,
        &selected.settings.model_info.slug,
        metadata.reason(),
        metadata.implementation(),
        result.as_ref().err(),
    );
    match result? {
        Generation::Ready(summary) => Ok(*summary),
        Generation::Refused(error, _) => Err(*error),
    }
}

/// 每个模型从未裁剪的快照开始。模型专属压缩指令、前缀、模态和推理信息不得跨模型复用。
async fn generate_for_model(
    sess: &Arc<Session>,
    step_context: &Arc<StepContext>,
    compaction_metadata: CompactionTurnMetadata,
    mut history: ContextManager,
    mut attempt: Attempt<'_>,
    request: &mut SamplingRequest,
    watchdog: &mut CompactionWatchdog,
) -> CodexResult<Generation> {
    let turn_context = &step_context.turn;
    let model_info = &step_context.settings.model_info;
    let retained_reasoning = last_turn_reasoning_for_raw_replay(
        history.annotated_items(),
        &model_info.slug,
        turn_context.provider.info().is_openai(),
    );
    let input_goal_ids = UserGoalUpdate::message_ids(history.raw_items());
    let fallback_instructions = prepare_instructions(sess, step_context, &mut history).await;
    let budget_audio = crate::compact_audio::applies(turn_context, &model_info.input_modalities);
    let mut client_session = sess
        .services
        .model_client
        .new_session_for_provider(Arc::clone(&turn_context.provider));

    let mut recovery = Recovery {
        sess,
        step: step_context,
        phase: compaction_metadata.phase(),
        stream: ResponsesStreamRetryState::default(),
        audio_retries: 0,
        budget_audio,
        allow_prefix: !matches!(attempt, Attempt::Selected(..)),
    };
    let compaction_response = 'rebuild_prompt: loop {
        let mut prepared = build_prompt(
            sess,
            step_context,
            &history,
            &fallback_instructions,
            budget_audio,
            &mut client_session,
            recovery.allow_prefix,
        )
        .await;

        let responses_metadata = sess
            .compaction_responses_metadata(step_context, compaction_metadata)
            .await;

        loop {
            watchdog.begin_attempt()?;
            let result = drain_to_completed(
                request,
                sess,
                step_context,
                &mut client_session,
                &responses_metadata,
                &prepared.prompt,
                attempt,
                watchdog,
            )
            .await;
            if let Err(error) = &result {
                watchdog.record_error(error);
            }
            // 只有旧模型的首个出站请求能移交。普通重试、流中断和媒体修正都不能重新获得资格。
            if matches!(attempt, Attempt::Previous(_)) {
                attempt = Attempt::Regular(CompactionPhase::PreTurn);
            }
            match result {
                Ok(CompactionAttemptOutcome::BalanceRefused(error, binding)) => {
                    watchdog.record_error(&error);
                    return Ok(Generation::Refused(error, binding));
                }
                // 目标拒绝、超窗或断流时不裁剪历史、不再重发，让上层保留本轮输入。
                Err(error) if matches!(attempt, Attempt::Selected(..)) => return Err(error),
                Ok(CompactionAttemptOutcome::Completed(response)) => {
                    break 'rebuild_prompt response;
                }
                Ok(CompactionAttemptOutcome::InvalidDeepSeekSummary(invalid)) => {
                    // 无效摘要是本地语义校验结果，不是可重试的传输错误。
                    // 携带工具声明时仅撤销一次前缀优化，完整历史保持不变；
                    // 基线请求仍无摘要则立即失败，避免反复计费且不能改善结果。
                    if prepared.reused_tools {
                        recovery.allow_prefix = false;
                        recovery.stream = ResponsesStreamRetryState::default();
                        continue 'rebuild_prompt;
                    }
                    return Err(invalid.into_error());
                }
                Err(error) => {
                    match recovery
                        .recover(error, &mut prepared, &mut client_session, watchdog)
                        .await?
                    {
                        Retry::Audio => continue,
                        Retry::DiscardPrefix => recovery.allow_prefix = false,
                        Retry::TrimHistory => {
                            history.remove_first_item();
                        }
                        Retry::Rebuild => {}
                    }
                    continue 'rebuild_prompt;
                }
            }
        }
    };

    Ok(Generation::Ready(Box::new(Summary {
        response: compaction_response,
        history,
        retained_reasoning,
        input_goal_ids,
        model_hash: model_info.comp_hash.clone(),
    })))
}

/// 为本次模型生成独立压缩指令。增量窗口已有指令时优先使用其记录。
async fn prepare_instructions(
    sess: &Session,
    step_context: &StepContext,
    history: &mut ContextManager,
) -> BaseInstructions {
    let turn_context = &step_context.turn;
    let model_info = &step_context.settings.model_info;
    let prompt = RenderedFragment::new(
        "user",
        AnnotatedContent::text(
            turn_context
                .config
                .compact_prompt
                .as_deref()
                .unwrap_or(SUMMARIZATION_PROMPT),
            ContentItemKind("compaction.prompt".to_string()),
            ContentItemMetadata::harness(),
        ),
    );
    let mut initial_input_for_turn = ResponseItem::from(prompt);
    append_deepseek_compaction_directive(&mut initial_input_for_turn, &model_info.slug);

    history.record_items(
        &[initial_input_for_turn],
        model_info.truncation_policy.into(),
    );
    let mut fallback_instructions = sess.get_prompt_base_instructions().await;
    if let Some(text) = history
        .raw_items()
        .find_map(BaseInstructionsFragment::text_from_item)
    {
        fallback_instructions.text = text.to_owned();
    } else if history.has_tool_declarations() {
        // An incremental window has no recorded base item when its instructions are empty.
        fallback_instructions.text.clear();
    }

    fallback_instructions
}

struct PreparedPrompt {
    prompt: Arc<Prompt>,
    metadata: Vec<Option<CodexHarnessMetadata>>,
    reused_tools: bool,
}

enum Retry {
    Audio,
    DiscardPrefix,
    TrimHistory,
    Rebuild,
}

/// 重试状态仅属于单个模型。目标模型错误直接返回，永远不会进入这个恢复流程。
struct Recovery<'a> {
    sess: &'a Session,
    step: &'a StepContext,
    phase: CompactionPhase,
    stream: ResponsesStreamRetryState,
    audio_retries: usize,
    budget_audio: bool,
    allow_prefix: bool,
}

impl Recovery<'_> {
    async fn recover(
        &mut self,
        error: CodexErr,
        prepared: &mut PreparedPrompt,
        client: &mut ModelClientSession,
        watchdog: &CompactionWatchdog,
    ) -> CodexResult<Retry> {
        if error.retry_disabled() {
            return Err(error);
        }
        if self.budget_audio
            && crate::compact_audio::retry_compaction(
                error.details(),
                &mut self.audio_retries,
                self.step.turn.history_sequence_at_start,
                &mut Arc::make_mut(&mut prepared.prompt).input,
                &mut prepared.metadata,
            )
        {
            client.discard_websocket_continuation("audio_retry");
            return Ok(Retry::Audio);
        }
        match error.details() {
            CodexErrorDetails::Interrupted
            | CodexErrorDetails::TurnAborted
            | CodexErrorDetails::SessionBudgetExceeded
            | CodexErrorDetails::CompactionTimeout
            | CodexErrorDetails::ResponseIncomplete(_) => return Err(error),
            CodexErrorDetails::ContextWindowExceeded => {
                // 先移除复用工具前缀。只有普通压缩的基线请求仍超窗才可裁剪请求副本。
                self.stream = ResponsesStreamRetryState::default();
                if prepared.reused_tools {
                    return Ok(Retry::DiscardPrefix);
                }
                if prepared.prompt.input.len() > 1 {
                    error!(
                        "Context window exceeded while compacting; removing oldest history item"
                    );
                    return Ok(Retry::TrimHistory);
                }
                self.sess.set_total_tokens_full(&self.step.turn).await;
                return Err(error);
            }
            _ => {}
        }
        handle_response_stream_error_with_watchdog(
            &mut self.stream,
            error,
            client,
            self.sess,
            self.step,
            ResponsesStreamRequest::LocalCompaction(self.phase),
            Some(watchdog),
        )
        .or_cancel(&self.step.turn_cancellation)
        .await??;
        // 音频修正后只能重发已修正的请求，重建会恢复服务端刚拒绝的内容。
        Ok(if self.audio_retries == 0 {
            Retry::Rebuild
        } else {
            Retry::Audio
        })
    }
}

/// 旧模型的请求缓存和音频修正只属于它自己的本次尝试。
async fn build_prompt(
    sess: &Session,
    step_context: &StepContext,
    history: &ContextManager,
    fallback_instructions: &BaseInstructions,
    budget_audio: bool,
    client_session: &mut ModelClientSession,
    allow_deepseek_prefix_reuse: bool,
) -> PreparedPrompt {
    let model_info = &step_context.settings.model_info;
    let turn_context = &step_context.turn;
    // 每次按当前模型重新投影，音频修正只作用于请求副本。
    let mut turn_input = history
        .clone()
        .for_prompt_annotated(
            &model_info.input_modalities,
            sess.services.image_store.as_ref(),
        )
        .await;
    if budget_audio {
        crate::compact_audio::trim_request(&mut turn_input, &history.file_audio_durations);
    }
    let (mut turn_input, metadata): (Vec<_>, Vec<_>) = turn_input
        .into_iter()
        .map(|entry| (entry.item, entry.metadata))
        .unzip();
    sess.services
        .executed_tool_calls
        .attach_to_compaction_prompt(&mut turn_input);

    let base_instructions = if turn_input
        .iter()
        .any(|item| BaseInstructionsFragment::text_from_item(item).is_some())
    {
        BaseInstructions {
            text: String::new(),
            provenance: None,
        }
    } else {
        fallback_instructions.clone()
    };
    let mut prompt = Prompt {
        input: turn_input,
        base_instructions,
        prompt_cache_ttl: turn_context.prompt_cache_ttl,
        cyber_access_program: turn_context.cyber_access_program,
        saved_program: turn_context.extension_data.get(),
        ..Default::default()
    };
    let reused_deepseek_tools = allow_deepseek_prefix_reuse
        && client_session.reuse_deepseek_compaction_prefix(&mut prompt, &model_info.slug);

    PreparedPrompt {
        prompt: Arc::new(prompt),
        metadata,
        reused_tools: reused_deepseek_tools,
    }
}

/// 普通压缩继续走现有传输策略。接手请求使用干净的 HTTP 状态，在钩子之后核对
/// 账号并禁用重发，避免跨账号发送历史或重复计费。
pub(super) async fn open_stream(
    request: &mut SamplingRequest,
    sess: &Arc<Session>,
    step_context: &Arc<StepContext>,
    client_session: &mut ModelClientSession,
    responses_metadata: &CodexResponsesMetadata,
    prompt: &Arc<Prompt>,
    attempt: Attempt<'_>,
) -> CodexResult<SamplingStream> {
    let settings = &step_context.settings;
    let cancellation = &step_context.turn_cancellation;
    let sampling = SamplingOptions {
        reasoning_effort: sess
            .reasoning_effort_for_request(settings, RequestEffortUsage::Compaction)
            .await,
        reasoning_summary: settings.reasoning_summary,
        service_tier: settings.service_tier.clone(),
    };
    // 本地压缩沿用既有追踪边界，避免把它误记为远程压缩。
    let trace = InferenceTraceContext::disabled();
    request.prepare_transport(client_session);
    let send = async {
        if let Attempt::Selected(owner, binding) = attempt {
            let mut state = ResponsesTurnState::for_compaction_handoff(owner.cloned(), binding);
            return client_session
                .responses_http_executor()
                .stream_responses_http(
                    &mut state,
                    owner.cloned(),
                    None,
                    prompt,
                    &settings.model_info,
                    &step_context.session_telemetry,
                    sampling,
                    responses_metadata,
                    &trace,
                )
                .await;
        }
        if let Attempt::Previous(owner) = attempt {
            client_session.mark_previous_compactor(owner)?;
        }
        client_session
            .open_model_response(
                prompt,
                &settings.model_info,
                &step_context.session_telemetry,
                sampling,
                responses_metadata,
                &trace,
            )
            .await
    };
    request
        .open(
            sess,
            step_context,
            &settings.model_info.slug,
            cancellation,
            send,
        )
        .await
}
