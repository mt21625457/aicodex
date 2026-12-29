//! 压缩移交只在同一个请求生命周期内有效。主账号由 AuthOwner 验证，独立的网关
//! 登录还需比对两次实际解析出的身份。没有可靠的首发拒绝证据时不允许移交。
use super::CurrentClientSetup;
use super::ModelClientSession;
use super::ResponsesTurnState;
use codex_login::AuthOwner;
use codex_login::default_client::ClientRedirectPolicy;
use codex_model_provider_info::GatewayOAuthDelivery;
use codex_model_provider_info::ModelProviderInfo;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result;
use sha2::Digest;
use sha2::Sha256;

/// 仅在本次压缩内比较，不记录、不持久化。刷新后无法确认同一登录时也停止移交。
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct GatewayBinding(Option<[u8; 32]>);

impl GatewayBinding {
    fn capture(provider: &ModelProviderInfo, setup: &CurrentClientSetup) -> Option<Self> {
        let Some(gateway) = &provider.gateway_oauth else {
            return Some(Self::default());
        };
        // CombinedAuth 已经绑定本次请求的网关头，不再单独查询可能刚切换的凭据存储。
        let Ok(headers) = setup.api_auth.to_auth_headers() else {
            tracing::warn!(
                operation = "context.compact",
                code = "gateway_binding_unavailable",
                "cannot verify gateway identity for compaction handoff"
            );
            return None;
        };
        let value = match gateway.delivery() {
            GatewayOAuthDelivery::Header { name, .. } => headers.get(name.as_str()),
            GatewayOAuthDelivery::Cookie { .. } => headers.get(http::header::COOKIE),
        }?;
        Some(Self(Some(Sha256::digest(value.as_bytes()).into())))
    }
}

#[derive(Default)]
pub(super) enum CompactionDispatch {
    #[default]
    Normal,
    Previous,
    PreviousRetry,
    Rejected(GatewayBinding),
    Selected(GatewayBinding),
}

impl CompactionDispatch {
    pub(super) fn is_bound(&self) -> bool {
        !matches!(self, Self::Normal)
    }

    /// 两次请求都不允许 307/308 重放正文。只有目标模型禁用传输重试和认证重试。
    pub(super) fn prepare(
        &self,
        provider: &ModelProviderInfo,
        setup: &mut CurrentClientSetup,
    ) -> Result<Option<GatewayBinding>> {
        if !self.is_bound() {
            return Ok(None);
        }
        setup.redirect_policy = ClientRedirectPolicy::Reject;
        if matches!(self, Self::PreviousRetry) {
            return Ok(None);
        }
        let binding = GatewayBinding::capture(provider, setup);
        if let Self::Selected(expected) = self {
            if binding != Some(*expected) {
                return Err(CodexErr::TurnAborted);
            }
            setup.api_provider.retry.max_attempts = 0;
        }
        Ok(binding)
    }
}

impl ModelClientSession {
    pub(crate) fn mark_previous_compactor(&mut self, owner: Option<&AuthOwner>) -> Result<()> {
        self.turn_state.compaction = CompactionDispatch::Previous;
        self.turn_state.check_compaction_owner(owner)
    }

    /// 消费首发资格。后续重试仍要绑定原账号并禁止重定向。
    pub(crate) fn take_compaction_rejection(&mut self) -> Option<GatewayBinding> {
        let dispatch = &mut self.turn_state.compaction;
        if !dispatch.is_bound() {
            return None;
        }
        match std::mem::replace(dispatch, CompactionDispatch::PreviousRetry) {
            CompactionDispatch::Rejected(binding) => Some(binding),
            _ => None,
        }
    }
}

impl ResponsesTurnState {
    /// 在重置路由缓存之前校验身份，防止解析新账号时连同压缩限制一起清除。
    pub(super) fn check_compaction_owner(&self, owner: Option<&AuthOwner>) -> Result<()> {
        if self.compaction.is_bound()
            && (self.owner.as_ref() != owner || owner.is_some_and(|owner| !owner.is_current()))
        {
            return Err(CodexErr::TurnAborted);
        }
        Ok(())
    }

    pub(crate) fn for_compaction_handoff(
        owner: Option<AuthOwner>,
        binding: GatewayBinding,
    ) -> Self {
        let mut state = Self::new(owner, None);
        state.compaction = CompactionDispatch::Selected(binding);
        state
    }
}

/// 主身份保持不变时，独立的网关登录仍可能在两次模型请求之间变化。
#[cfg(test)]
#[tokio::test]
async fn compaction_binds_the_resolved_gateway_credential() -> anyhow::Result<()> {
    use codex_http_client::HttpClientFactory;
    use codex_http_client::OutboundProxyPolicy;
    use codex_login::AuthManager;
    use codex_login::CodexAuth;
    use codex_model_provider::test_support::seed_gateway_auth;
    use serde_json::json;
    use wiremock::Mock;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::path;

    let server = core_test_support::responses::start_mock_server().await;
    Mock::given(path("/token"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"access_token": "second-fixture", "expires_in": 3600})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let info: ModelProviderInfo = toml::from_str(&format!(
        r#"
name = "gateway"
base_url = "{base}/v1"
requires_openai_auth = false
[gateway_oauth]
authorization_url = "{base}/authorize"
token_url = "{base}/token"
client_id = "test"
"#,
        base = server.uri()
    ))?;
    let home = tempfile::tempdir()?;
    let primary = AuthManager::from_auth_for_testing_with_home(
        CodexAuth::create_dummy_chatgpt_auth_for_testing(),
        home.path().to_path_buf(),
    );
    let gateway = seed_gateway_auth(
        &info,
        &primary,
        json!({"access_token":"first-fixture","refresh_token":"fixture","expires_at":i64::MAX}),
    );
    let provider = codex_model_provider::create_model_provider(info.clone(), Some(primary));
    let setup = || {
        codex_model_provider::resolve_request(
            provider.as_ref(),
            None,
            None,
            HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        )
    };
    let mut previous = setup().await?;
    let binding = CompactionDispatch::Previous
        .prepare(&info, &mut previous)?
        .expect("binding");
    let selected = CompactionDispatch::Selected(binding);
    let mut same = setup().await?;
    selected.prepare(&info, &mut same)?;
    assert_eq!(same.api_provider.retry.max_attempts, 0);
    assert!(matches!(
        same.http_redirect_policy(),
        ClientRedirectPolicy::Reject
    ));

    gateway.refresh_access_token("first-fixture").await?;
    let mut changed = setup().await?;
    assert_eq!(previous.auth_owner, changed.auth_owner);
    assert!(matches!(
        selected
            .prepare(&info, &mut changed)
            .err()
            .expect("gateway changed")
            .details(),
        codex_protocol::error::CodexErrorDetails::TurnAborted
    ));
    Ok(())
}
