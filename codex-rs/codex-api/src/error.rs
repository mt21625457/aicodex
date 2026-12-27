use crate::rate_limits::RateLimitError;
use codex_client::TransportError;
use codex_http_client::RetryAfter;
use codex_protocol::error::AudioInputErrorKind;
use codex_protocol::error::CodexErrorSubreason;
use codex_protocol::error::ResponseIncompleteError;
use codex_protocol::error::SpendLimitScope;
use codex_protocol::protocol::MisalignmentErrorDetails;
use http::StatusCode;
use serde_json::Value;
use std::fmt;
use thiserror::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderMediaErrorKind {
    RequestTooLarge,
    ImageTooLarge,
    ImageDimensionsTooLarge,
    InvalidImage,
    DocumentTooLarge,
    InvalidDocument,
    PasswordProtectedDocument,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderStreamErrorKind {
    IdleTimeout,
    ClosedBeforeMessageStart,
    ClosedAfterMessageStartBeforeStop,
    ProviderError,
    ParseError,
    TransportError,
}

impl ProviderStreamErrorKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::IdleTimeout => "idle_timeout",
            Self::ClosedBeforeMessageStart => "closed_before_message_start",
            Self::ClosedAfterMessageStartBeforeStop => "closed_after_message_start_before_stop",
            Self::ProviderError => "provider_error",
            Self::ParseError => "parse_error",
            Self::TransportError => "transport_error",
        }
    }
}

impl fmt::Display for ProviderStreamErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl ProviderMediaErrorKind {
    pub(crate) fn classify(status: Option<StatusCode>, message: &str) -> Option<Self> {
        let lower = message.to_ascii_lowercase();
        if status == Some(StatusCode::PAYLOAD_TOO_LARGE) {
            return Some(Self::RequestTooLarge);
        }
        if matches!(
            status,
            Some(StatusCode::BAD_REQUEST | StatusCode::INTERNAL_SERVER_ERROR) | None
        ) && lower.contains("could not process image")
        {
            return Some(Self::InvalidImage);
        }
        if !matches!(status, Some(StatusCode::BAD_REQUEST) | None) {
            return None;
        }
        if lower.contains("image exceeds") && lower.contains("maximum") {
            return Some(Self::ImageTooLarge);
        }
        if lower.contains("image dimensions exceed") && lower.contains("many-image") {
            return Some(Self::ImageDimensionsTooLarge);
        }
        if lower.contains("valid image")
            || lower.contains("invalid image")
            || lower.contains("image cannot be empty")
        {
            return Some(Self::InvalidImage);
        }
        if lower.contains("maximum of") && lower.contains("pdf pages") {
            return Some(Self::DocumentTooLarge);
        }
        if lower.contains("pdf specified is password protected") {
            return Some(Self::PasswordProtectedDocument);
        }
        if lower.contains("pdf specified was not valid") || lower.contains("invalid document") {
            return Some(Self::InvalidDocument);
        }
        None
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::RequestTooLarge => "request_too_large",
            Self::ImageTooLarge => "image_too_large",
            Self::ImageDimensionsTooLarge => "image_dimensions_too_large",
            Self::InvalidImage => "invalid_image",
            Self::DocumentTooLarge => "document_too_large",
            Self::InvalidDocument => "invalid_document",
            Self::PasswordProtectedDocument => "password_protected_document",
        }
    }
}

impl fmt::Display for ProviderMediaErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Error)]
pub enum ApiError {
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error("api error {status}: {message}")]
    Api { status: StatusCode, message: String },
    #[error("stream error: {0}")]
    Stream(String),
    #[error("malformed provider response: {message}")]
    MalformedResponse { message: String },
    #[error("provider stream error ({kind}): {message}")]
    StreamFailure {
        kind: ProviderStreamErrorKind,
        message: String,
    },
    #[error("provider stream idle timeout: {message}")]
    StreamIdleTimeout { message: String },
    #[error("provider media error ({kind}): {message}")]
    ProviderMedia {
        kind: ProviderMediaErrorKind,
        message: String,
    },
    #[error("websocket request exceeds the peer's message size limit")]
    WebsocketMessageTooLarge,
    #[error("stream error: Incomplete response returned, reason: content_filter")]
    ContentFilter,
    #[error(transparent)]
    ResponseIncomplete(Box<ResponseIncompleteError>),
    #[error("context window exceeded")]
    ContextWindowExceeded,
    #[error("quota exceeded")]
    QuotaExceeded,
    #[error("spend limit exceeded")]
    SpendLimitExceeded(SpendLimitScope),
    #[error("{message}")]
    GatewaySpendLimitExceeded { message: String },
    #[error("usage not included")]
    UsageNotIncluded,
    #[error("session budget exceeded")]
    SessionBudgetExceeded,
    #[error("retryable error: {message}")]
    Retryable {
        message: String,
        retry_after: Option<RetryAfter>,
    },
    #[error("rate limit exceeded: {message}")]
    RateLimitExceeded {
        message: String,
        retry_after: Option<RetryAfter>,
    },
    #[error("rate limit: {0}")]
    RateLimit(String),
    #[error("invalid request: {message}")]
    InvalidRequest { message: String },
    #[error("{message}")]
    AccessProgramNotEnabled { message: String },
    #[error("{message}")]
    StrongSessionRequired { message: String },
    #[error("{message}")]
    InvalidAudioInput {
        message: String,
        kind: AudioInputErrorKind,
    },
    #[error("{message}")]
    ModelNotFound {
        message: String,
        status: Option<StatusCode>,
        subreason: Option<CodexErrorSubreason>,
    },
    #[error("invalid prompt: {message}")]
    InvalidPrompt { message: String },
    #[error("{message}")]
    InferenceHookDenied { message: String },
    #[error("{message}")]
    ContentPolicyViolation {
        message: String,
        status: Option<StatusCode>,
    },
    #[error("cyber policy: {message}")]
    CyberPolicy { message: String },
    #[error("bio policy: {message}")]
    BioPolicy { message: String },
    #[error("misalignment policy violation: {message}")]
    MisalignmentPolicyViolation {
        message: String,
        misalignment: Option<MisalignmentErrorDetails>,
    },
    #[error("Flex capacity unavailable.")]
    FlexUnavailable,
    /// Server-confirmed capacity failure on a policy-restricted route.
    #[error("policy-restricted capacity unavailable")]
    PolicyCapacityUnavailable { retry_after: Option<RetryAfter> },
    #[error("server overloaded")]
    ServerOverloaded { retry_after: Option<RetryAfter> },
}

impl From<RateLimitError> for ApiError {
    fn from(err: RateLimitError) -> Self {
        Self::RateLimit(err.to_string())
    }
}

/// Responses uses the same code and parameter for per-recording and combined
/// limits. Only its exact combined-limit message permits dropping history.
fn audio_input_error_kind(code: &str, message: Option<&str>) -> AudioInputErrorKind {
    if code != "audio_too_large" {
        return AudioInputErrorKind::Recording;
    }
    let message = message.unwrap_or_default().trim();
    match message {
        "The combined audio input is too large." => return AudioInputErrorKind::CombinedTooLarge,
        "The audio input is too long." => return AudioInputErrorKind::RecordingTooLong,
        "The audio input is too large." => return AudioInputErrorKind::Recording,
        _ => {}
    }

    // For encoded recordings the sanitizer includes the measured duration
    // or file-size limit. Recognize only those complete message formats.
    let positive = |s: &str| s.parse::<f64>().ok().filter(|n| n.is_finite() && *n > 0.0);
    if let Some((duration, limit)) = message
        .strip_prefix("Audio duration ")
        .and_then(|s| s.strip_suffix('.'))
        .and_then(|s| s.split_once(" exceeds maximum duration of "))
        && let (Some(duration), Some(limit)) = (positive(duration), positive(limit))
        && duration > limit
    {
        return AudioInputErrorKind::RecordingTooLong;
    }
    if message
        .strip_prefix("Audio must be less than ")
        .and_then(|s| s.strip_suffix(" MB in size."))
        .and_then(positive)
        .is_some()
    {
        return AudioInputErrorKind::Recording;
    }
    AudioInputErrorKind::UnknownSizeLimit
}

pub(crate) const STRONG_SESSION_REQUIRED: &str = "daybreak_red_strong_session_required";
pub(crate) const STRONG_SESSION_GUIDANCE: &str =
    "Sign in again with a passkey or SSO, then reconnect the app and retry.";

pub(crate) fn gateway_spend_limit_message(error: &Value) -> Option<String> {
    if error["type"] != "usage_limit_reached" || error["code"] != "spend_limit_reached" {
        return None;
    }
    Some(
        error
            .get("message")
            .and_then(Value::as_str)
            .filter(|message| !message.trim().is_empty())
            .unwrap_or(
                "You've reached your spend limit. Contact your administrator for more access.",
            )
            .to_owned(),
    )
}

pub(crate) fn parse_terminal_provider_error(
    error: Option<&Value>,
    status: Option<StatusCode>,
) -> Option<ApiError> {
    let error = error?;
    // HTTP 429 keeps the optional rate-limit snapshot in the API bridge.
    if status.is_none()
        && let Some(message) = gateway_spend_limit_message(error)
    {
        return Some(ApiError::GatewaySpendLimitExceeded { message });
    }
    let code = error
        .get("code")
        .and_then(Value::as_str)
        .filter(|code| !code.is_empty());
    // Streaming providers sometimes omit the code and send only the quota type.
    // Leave HTTP classification to the status-aware API bridge.
    let Some(code) = code else {
        return match (status, error.get("type").and_then(Value::as_str)) {
            (None, Some("insufficient_quota")) => Some(ApiError::QuotaExceeded),
            (None, Some("usage_not_included")) => Some(ApiError::UsageNotIncluded),
            _ => None,
        };
    };
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .filter(|message| !message.trim().is_empty());
    match (code, status) {
        ("spend_limit_reached", None) if error["type"] == "insufficient_quota" => {
            Some(ApiError::QuotaExceeded)
        }
        ("insufficient_quota" | "credit_balance_exhausted", None) => Some(ApiError::QuotaExceeded),
        ("usage_not_included", None) => Some(ApiError::UsageNotIncluded),
        ("invalid_prompt", None) => {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Invalid request.")
                .to_owned();
            Some(
                match ProviderMediaErrorKind::classify(/*status*/ None, &message) {
                    Some(kind) => ApiError::ProviderMedia { kind, message },
                    None => ApiError::InvalidPrompt { message },
                },
            )
        }
        ("misalignment_policy_violation", None) => Some(ApiError::MisalignmentPolicyViolation {
            message: message
                .unwrap_or("This request was blocked due to a misalignment policy violation.")
                .to_owned(),
            misalignment: error.get("misalignment").cloned().and_then(|details| {
                serde_json::from_value::<MisalignmentErrorDetails>(details).ok()
            }),
        }),
        ("api_key_spend_limit_exceeded", None | Some(StatusCode::TOO_MANY_REQUESTS)) => {
            Some(ApiError::SpendLimitExceeded(SpendLimitScope::ApiKey))
        }
        ("project_spend_limit_exceeded", None | Some(StatusCode::TOO_MANY_REQUESTS)) => {
            Some(ApiError::SpendLimitExceeded(SpendLimitScope::Project))
        }
        ("organization_spend_limit_exceeded", None | Some(StatusCode::TOO_MANY_REQUESTS)) => {
            Some(ApiError::SpendLimitExceeded(SpendLimitScope::Organization))
        }

        ("inference_hook_denied", None | Some(StatusCode::FORBIDDEN)) => {
            Some(ApiError::InferenceHookDenied {
                message: message
                    .unwrap_or("Your workspace inference hook blocked this request.")
                    .to_owned(),
            })
        }
        ("context_length_exceeded", None | Some(StatusCode::BAD_REQUEST)) => {
            Some(ApiError::ContextWindowExceeded)
        }
        // A non-streaming 400 already follows the ordinary invalid-request path.
        ("invalid_access_program" | "unsupported_access_program", None) => {
            Some(ApiError::InvalidRequest {
                message: message
                    .unwrap_or("The requested access program cannot be used with this model.")
                    .to_owned(),
            })
        }
        ("content_policy_violation", None | Some(StatusCode::BAD_REQUEST)) => {
            Some(ApiError::ContentPolicyViolation {
                message: message
                    .unwrap_or("The input was rejected by the content policy.")
                    .to_owned(),
                status,
            })
        }
        ("cyber_policy", None) => Some(ApiError::CyberPolicy {
            message: message
                .unwrap_or("This request has been flagged for possible cybersecurity risk.")
                .to_owned(),
        }),
        ("bio_policy", None) => Some(ApiError::BioPolicy {
            message: message
                .unwrap_or("This content was flagged for possible biological risk.")
                .to_owned(),
        }),
        // HTTP 403s retain their request ID and headers in the API bridge.
        (STRONG_SESSION_REQUIRED, None) => Some(ApiError::StrongSessionRequired {
            message: message.unwrap_or(STRONG_SESSION_GUIDANCE).to_owned(),
        }),
        ("access_program_not_enabled", None) => Some(ApiError::AccessProgramNotEnabled {
            message: message
                .unwrap_or("The requested access program is not enabled.")
                .to_owned(),
        }),
        ("budget_reached", None | Some(StatusCode::BAD_REQUEST)) => {
            Some(ApiError::SessionBudgetExceeded)
        }
        (
            "audio_too_large"
            | "audio_too_short"
            | "invalid_audio"
            | "invalid_audio_data"
            | "invalid_audio_format"
            | "missing_audio_sample_rate",
            None | Some(StatusCode::BAD_REQUEST),
        ) => Some(ApiError::InvalidAudioInput {
            kind: audio_input_error_kind(code, message),
            message: message.unwrap_or("Invalid audio input.").to_owned(),
        }),
        ("flex_unavailable", None | Some(StatusCode::TOO_MANY_REQUESTS)) => {
            Some(ApiError::FlexUnavailable)
        }
        (
            "model_not_found",
            None | Some(StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND),
        ) => Some(ApiError::ModelNotFound {
            message: message.unwrap_or(code).to_owned(),
            status,
            subreason: match (status, error.get("subreason").and_then(Value::as_str)) {
                (Some(StatusCode::BAD_REQUEST), Some("model_not_in_accessible_catalog")) => {
                    Some(CodexErrorSubreason::ModelNotInAccessibleCatalog)
                }
                _ => None,
            },
        }),
        _ => None,
    }
}

impl From<crate::AuthError> for ApiError {
    fn from(error: crate::AuthError) -> Self {
        Self::Transport(error.into())
    }
}
