use crate::TransportError;
use crate::error::ApiError;
use crate::error::ProviderMediaErrorKind;
use crate::error::ProviderStreamErrorKind;
use crate::error::STRONG_SESSION_GUIDANCE;
use crate::error::STRONG_SESSION_REQUIRED;
use crate::error::gateway_spend_limit_message;
use crate::error::parse_terminal_provider_error;
use crate::rate_limits::parse_promo_message;
use crate::rate_limits::parse_rate_limit_for_limit;
use crate::rate_limits::parse_rate_limit_reached_type;
use base64::Engine;
use chrono::DateTime;
use chrono::Utc;
use codex_http_client::CodexHeaderMap;
use codex_protocol::auth::PlanType;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::CodexErrorSubreason;
use codex_protocol::error::ConnectionFailedError;
use codex_protocol::error::ProviderRejection;
use codex_protocol::error::RetryLimitReachedError;
use codex_protocol::error::UnexpectedResponseError;
use codex_protocol::error::UsageLimitReachedError;
use codex_protocol::protocol::MisalignmentErrorDetails;
use http::HeaderMap;
use serde::Deserialize;
use serde_json::Value;

pub fn map_api_error(err: ApiError) -> CodexErr {
    let retry_disabled = matches!(
        &err,
        ApiError::Transport(TransportError::Http { headers: Some(headers), .. })
            if server_disables_retry(headers)
    );
    let retry_after = match &err {
        ApiError::Retryable { retry_after, .. }
        | ApiError::RateLimitExceeded { retry_after, .. }
        | ApiError::ServerOverloaded { retry_after }
        | ApiError::PolicyCapacityUnavailable { retry_after }
        | ApiError::Transport(TransportError::Http { retry_after, .. }) => *retry_after,
        ApiError::Transport(_)
        | ApiError::Api { .. }
        | ApiError::MalformedResponse { .. }
        | ApiError::StreamFailure { .. }
        | ApiError::StreamIdleTimeout { .. }
        | ApiError::ProviderMedia { .. }
        | ApiError::Stream(_)
        | ApiError::WebsocketMessageTooLarge
        | ApiError::ContentFilter
        | ApiError::ResponseIncomplete(_)
        | ApiError::ContextWindowExceeded
        | ApiError::SpendLimitExceeded(_)
        | ApiError::GatewaySpendLimitExceeded { .. }
        | ApiError::QuotaExceeded
        | ApiError::UsageNotIncluded
        | ApiError::SessionBudgetExceeded
        | ApiError::FlexUnavailable
        | ApiError::RateLimit(_)
        | ApiError::InvalidRequest { .. }
        | ApiError::AccessProgramNotEnabled { .. }
        | ApiError::StrongSessionRequired { .. }
        | ApiError::InvalidAudioInput { .. }
        | ApiError::ModelNotFound { .. }
        | ApiError::InvalidPrompt { .. }
        | ApiError::InferenceHookDenied { .. }
        | ApiError::ContentPolicyViolation { .. }
        | ApiError::CyberPolicy { .. }
        | ApiError::BioPolicy { .. }
        | ApiError::MisalignmentPolicyViolation { .. } => None,
    };
    let error = map_api_error_details(err);
    let error = if retry_disabled {
        error.without_retry()
    } else {
        error
    };
    match retry_after {
        Some(retry_after) => error.with_retry_after(retry_after),
        None => error,
    }
}

impl ApiError {
    /// Callers that implement their own HTTP retries must distinguish transient
    /// rate limits from quota rejections and respect explicit retry suppression.
    pub fn http_retry_forbidden(&self) -> bool {
        let (status, body) = match self {
            Self::Transport(TransportError::Http {
                status,
                headers,
                body,
                ..
            }) => {
                if headers.as_ref().is_some_and(server_disables_retry) {
                    return true;
                }
                (*status, body.as_deref())
            }
            Self::Api { status, message } => (*status, Some(message.as_str())),
            _ => return false,
        };
        if !matches!(status.as_u16(), 402 | 403 | 429) {
            return false;
        }
        let body = body.and_then(|body| serde_json::from_str::<Value>(body).ok());
        http_provider_error(
            status,
            body.as_ref().and_then(|body| body.get("error")),
            None,
        )
        .is_some_and(|error| error.to_codex_protocol_error().is_usage_limit())
    }
}

fn map_usage_limit(error: &Value, headers: Option<&HeaderMap>) -> Option<CodexErr> {
    let limit_id = headers
        .map(CodexHeaderMap::from_http)
        .and_then(CodexHeaderMap::active_limit);
    let rate_limit_reached_type = headers.and_then(parse_rate_limit_reached_type);
    let rate_limits = headers
        .and_then(|map| parse_rate_limit_for_limit(map, limit_id))
        .map(|mut snapshot| {
            snapshot.rate_limit_reached_type = rate_limit_reached_type;
            Box::new(snapshot)
        });

    if let Some(message) = gateway_spend_limit_message(error) {
        let rate_limits = rate_limits.filter(|snapshot| {
            crate::rate_limits::has_rate_limit_data(snapshot)
                || snapshot.rate_limit_reached_type.is_some()
        });
        return Some(
            CodexErrorDetails::GatewaySpendLimitExceeded {
                message,
                rate_limits,
            }
            .into(),
        );
    }

    let usage = UsageLimitMetadata::deserialize(error).ok()?;
    let resets_at = usage
        .resets_at
        .and_then(|seconds| DateTime::<Utc>::from_timestamp(seconds, 0));
    Some(CodexErr::UsageLimitReached(UsageLimitReachedError {
        plan_type: usage.plan_type,
        resets_at,
        limit_window_minutes: usage
            .limit_window_minutes
            .as_ref()
            .and_then(Value::as_u64)
            .and_then(|minutes| u16::try_from(minutes).ok()),
        rate_limits,
        promo_message: headers.and_then(parse_promo_message),
        rate_limit_reached_type,
    }))
}

fn http_provider_error(
    status: http::StatusCode,
    error: Option<&Value>,
    headers: Option<&HeaderMap>,
) -> Option<CodexErr> {
    let error = error?;
    let error_type = error.get("type").and_then(Value::as_str);
    let terminal_error = parse_terminal_provider_error(Some(error), Some(status));
    // Preserve reset-window metadata when a 429 also names a spend scope.
    // Other terminal codes, such as flex_unavailable, retain their own semantics.
    if status == http::StatusCode::TOO_MANY_REQUESTS
        && error_type == Some("usage_limit_reached")
        && matches!(terminal_error, None | Some(ApiError::SpendLimitExceeded(_)))
    {
        return map_usage_limit(error, headers)
            .or_else(|| terminal_error.map(map_api_error_details));
    }
    if let Some(error) = terminal_error {
        return Some(map_api_error_details(error));
    }
    // Gateways also return quota errors with 402 and 403. Do not infer these from prose.
    if !matches!(status.as_u16(), 402 | 403 | 429) {
        return None;
    }
    if gateway_spend_limit_message(error).is_some() {
        return map_usage_limit(error, headers);
    }
    if error_type == Some("usage_not_included") {
        return Some(CodexErr::UsageNotIncluded);
    }
    if error_type == Some("insufficient_quota")
        || matches!(
            error.get("code").and_then(Value::as_str),
            Some(
                "insufficient_quota"
                    | "credit_balance_exhausted"
                    | "organization_spend_limit_exceeded"
                    | "project_spend_limit_exceeded"
                    | "organization_usage_limit_exceeded"
            )
        )
    {
        return Some(CodexErr::QuotaExceeded);
    }
    None
}

// Preserve the two historical message-only HTTP 400 shapes. Any additional
// field could identify a structured refusal and must keep its own semantics.
fn is_legacy_http_message(body: &Value) -> bool {
    let Some(body) = body.as_object().filter(|object| object.len() == 1) else {
        return false;
    };
    let message = body.get("detail").or_else(|| {
        body.get("error")?
            .as_object()
            .filter(|error| error.len() == 1)?
            .get("message")
    });
    message
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
}

fn map_api_error_details(err: ApiError) -> CodexErr {
    match err {
        ApiError::ContextWindowExceeded => CodexErr::ContextWindowExceeded,
        ApiError::SpendLimitExceeded(scope) => {
            CodexErrorDetails::APISpendLimitExceeded(scope).into()
        }
        ApiError::GatewaySpendLimitExceeded { message } => {
            CodexErrorDetails::GatewaySpendLimitExceeded {
                message,
                rate_limits: None,
            }
            .into()
        }
        ApiError::QuotaExceeded => CodexErr::QuotaExceeded,
        ApiError::UsageNotIncluded => CodexErr::UsageNotIncluded,
        ApiError::MalformedResponse { message } => CodexErr::MalformedProviderResponse(message),
        ApiError::StreamFailure { kind, message } => {
            CodexErr::Stream(provider_stream_error_message(kind, &message))
        }
        ApiError::StreamIdleTimeout { message } => CodexErr::Stream(provider_stream_error_message(
            ProviderStreamErrorKind::IdleTimeout,
            &message,
        )),
        ApiError::ProviderMedia { kind, message } => map_provider_media_error(kind, message),
        ApiError::SessionBudgetExceeded => CodexErr::SessionBudgetExceeded,
        ApiError::Retryable { message, .. } => CodexErr::Stream(message),
        ApiError::RateLimitExceeded { message, .. } => {
            CodexErr::new(CodexErrorDetails::RateLimitExceeded(message))
        }
        ApiError::Stream(msg) => CodexErr::Stream(msg),
        ApiError::WebsocketMessageTooLarge => {
            CodexErr::new(CodexErrorDetails::WebsocketMessageTooLarge)
        }
        ApiError::ContentFilter => CodexErr::new(CodexErrorDetails::ContentFilter),
        ApiError::ResponseIncomplete(incomplete) => {
            CodexErr::new(CodexErrorDetails::ResponseIncomplete(incomplete))
        }
        ApiError::ServerOverloaded { .. } => CodexErr::ServerOverloaded,
        ApiError::PolicyCapacityUnavailable { .. } => {
            CodexErr::new(CodexErrorDetails::PolicyCapacityUnavailable)
        }
        ApiError::FlexUnavailable => CodexErr::new(CodexErrorDetails::FlexUnavailable),
        ApiError::Api { status, message } => {
            let body = serde_json::from_str::<Value>(&message).ok();
            if let Some(error) = http_provider_error(
                status,
                body.as_ref().and_then(|body| body.get("error")),
                None,
            ) {
                return error;
            }
            if is_context_window_http_error(status, &message) {
                return CodexErr::ContextWindowExceeded;
            }
            let user_message = api_error_user_message(status, &message);
            CodexErr::UnexpectedStatus(UnexpectedResponseError {
                status,
                body: message,
                user_message,
                url: None,
                cf_ray: None,
                request_id: None,
                identity_authorization_error: None,
                identity_error_code: None,
            })
        }
        ApiError::InvalidRequest { message } => CodexErr::InvalidRequest(message),
        ApiError::AccessProgramNotEnabled { message } => {
            CodexErrorDetails::AccessProgramNotEnabled(ProviderRejection::Stream(message)).into()
        }
        ApiError::StrongSessionRequired { message } => {
            CodexErrorDetails::StrongSessionRequired(ProviderRejection::Stream(message)).into()
        }
        ApiError::InvalidAudioInput { message, kind } => {
            CodexErr::new(CodexErrorDetails::InvalidAudioInput { message, kind })
        }
        ApiError::ModelNotFound {
            message,
            status,
            subreason,
        } => CodexErr::new(CodexErrorDetails::ModelNotFound { message, status })
            .with_subreason(subreason),
        ApiError::InvalidPrompt { message } => {
            CodexErr::new(CodexErrorDetails::InvalidPrompt { message })
        }
        ApiError::InferenceHookDenied { message } => {
            CodexErr::new(CodexErrorDetails::InferenceHookDenied { message })
        }
        ApiError::ContentPolicyViolation { message, status } => {
            CodexErrorDetails::ContentPolicyViolation { message, status }.into()
        }
        ApiError::CyberPolicy { message } => {
            CodexErr::new(CodexErrorDetails::CyberPolicy { message })
        }
        ApiError::BioPolicy { message } => CodexErr::new(CodexErrorDetails::BioPolicy { message }),
        ApiError::MisalignmentPolicyViolation {
            message,
            misalignment,
        } => CodexErr::new(CodexErrorDetails::MisalignmentPolicyViolation {
            message,
            misalignment,
        }),
        ApiError::Transport(transport) => match transport {
            TransportError::Http {
                status,
                url,
                headers,
                body,
                ..
            } => {
                let response_headers = headers.as_ref().map(CodexHeaderMap::from_http);
                let body_text = body.unwrap_or_default();
                let parsed_body = serde_json::from_str::<Value>(&body_text).ok();
                let provider_error = parsed_body.as_ref().and_then(|body| body.get("error"));
                if let Some(error) = http_provider_error(status, provider_error, headers.as_ref()) {
                    return error;
                }

                if let Some(kind) = ProviderMediaErrorKind::classify(Some(status), &body_text) {
                    return map_provider_media_error(kind, body_text);
                }

                if status == http::StatusCode::SERVICE_UNAVAILABLE
                    && let Some(error) = provider_error
                {
                    match error.get("code").and_then(Value::as_str) {
                        Some("policy_capacity_unavailable") => {
                            return CodexErr::new(CodexErrorDetails::PolicyCapacityUnavailable);
                        }
                        Some("server_is_overloaded") => return CodexErr::ServerOverloaded,
                        Some("slow_down") => {
                            return CodexErr::new(CodexErrorDetails::RateLimitExceeded(
                                error
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_owned(),
                            ));
                        }
                        _ => {}
                    }
                }

                if (status == http::StatusCode::BAD_REQUEST
                    || status == http::StatusCode::FORBIDDEN)
                    && let Some(error) = provider_error
                    && error.get("code").and_then(Value::as_str)
                        == Some(MISALIGNMENT_POLICY_VIOLATION_ERROR_CODE)
                {
                    let message = error
                        .get("message")
                        .and_then(Value::as_str)
                        .filter(|message| !message.trim().is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| {
                            MISALIGNMENT_POLICY_VIOLATION_FALLBACK_MESSAGE.to_string()
                        });
                    return CodexErr::new(CodexErrorDetails::MisalignmentPolicyViolation {
                        message,
                        misalignment: error.get("misalignment").cloned().and_then(|details| {
                            serde_json::from_value::<MisalignmentErrorDetails>(details).ok()
                        }),
                    });
                }

                if status == http::StatusCode::BAD_REQUEST {
                    if is_context_window_http_error(status, &body_text) {
                        CodexErr::ContextWindowExceeded
                    } else if let Some(error) = provider_error
                        && let Some(
                            code @ (CYBER_POLICY_ERROR_CODE
                            | BIO_POLICY_ERROR_CODE
                            | INVALID_PROMPT_ERROR_CODE),
                        ) = error.get("code").and_then(Value::as_str)
                    {
                        let fallback_message = if code == BIO_POLICY_ERROR_CODE {
                            BIO_POLICY_FALLBACK_MESSAGE
                        } else if code == INVALID_PROMPT_ERROR_CODE {
                            INVALID_PROMPT_FALLBACK_MESSAGE
                        } else {
                            CYBER_POLICY_FALLBACK_MESSAGE
                        };
                        let message = error
                            .get("message")
                            .and_then(Value::as_str)
                            .filter(|message| !message.trim().is_empty())
                            .map(str::to_string)
                            .unwrap_or_else(|| fallback_message.to_string());
                        if code == BIO_POLICY_ERROR_CODE {
                            CodexErr::new(CodexErrorDetails::BioPolicy { message })
                        } else if code == INVALID_PROMPT_ERROR_CODE {
                            CodexErr::new(CodexErrorDetails::InvalidPrompt { message })
                        } else {
                            CodexErr::new(CodexErrorDetails::CyberPolicy { message })
                        }
                    } else if body_text
                        .contains("The image data you provided does not represent a valid image")
                    {
                        CodexErr::InvalidImageRequest()
                    } else {
                        let subreason = if parsed_body.as_ref().is_some_and(is_legacy_http_message)
                        {
                            Some(CodexErrorSubreason::LegacyHttpMessage)
                        } else {
                            provider_error.and_then(|error| {
                                (error.get("type")?.as_str()? == "invalid_request_error"
                                    && error.get("code")?.as_str()? == "unsupported_value")
                                    .then_some(CodexErrorSubreason::UnsupportedValue)
                            })
                        };
                        CodexErr::InvalidRequest(body_text).with_subreason(subreason)
                    }
                } else if status == http::StatusCode::INTERNAL_SERVER_ERROR {
                    CodexErr::InternalServerError
                } else if status == http::StatusCode::TOO_MANY_REQUESTS {
                    let code = provider_error.and_then(|error| error.get("code")?.as_str());
                    let subreason = (code == Some("route_rate_limit_exceeded"))
                        .then_some(CodexErrorSubreason::RouteRateLimitExceeded);
                    CodexErr::RetryLimit(RetryLimitReachedError {
                        status,
                        request_id: response_headers
                            .and_then(|headers| {
                                headers.preferred_request_id().or_else(|| headers.cf_ray())
                            })
                            .map(str::to_owned),
                    })
                    .with_subreason(subreason)
                } else {
                    let mut response = UnexpectedResponseError {
                        status,
                        user_message: api_error_user_message(status, &body_text),
                        body: body_text,
                        url,
                        cf_ray: response_headers
                            .and_then(CodexHeaderMap::cf_ray)
                            .map(str::to_owned),
                        request_id: response_headers
                            .and_then(CodexHeaderMap::preferred_request_id)
                            .map(str::to_owned),
                        identity_authorization_error: response_headers
                            .and_then(CodexHeaderMap::authorization_error)
                            .map(str::to_owned),
                        identity_error_code: response_headers.and_then(extract_x_error_json_code),
                    };
                    let body_code = parsed_body.as_ref().and_then(|body| {
                        ["/detail/code", "/error/code"]
                            .into_iter()
                            .find_map(|path| body.pointer(path)?.as_str())
                    });
                    let code = body_code.or(response.identity_error_code.as_deref());
                    match (status, code) {
                        (
                            http::StatusCode::FORBIDDEN,
                            Some("invalid_workspace_selected" | "codex_workspace_access_denied"),
                        ) => CodexErrorDetails::WorkspaceAccessDenied(response).into(),
                        (http::StatusCode::FORBIDDEN, Some(STRONG_SESSION_REQUIRED)) => {
                            response.user_message = Some(
                                response
                                    .extract_error_message()
                                    .unwrap_or_else(|| STRONG_SESSION_GUIDANCE.to_owned()),
                            );
                            CodexErrorDetails::StrongSessionRequired(ProviderRejection::Http(
                                response,
                            ))
                            .into()
                        }
                        (http::StatusCode::FORBIDDEN, Some("access_program_not_enabled")) => {
                            CodexErrorDetails::AccessProgramNotEnabled(ProviderRejection::Http(
                                response,
                            ))
                            .into()
                        }
                        (http::StatusCode::FORBIDDEN, Some("request_authorization_denied"))
                            if body_code.is_some() =>
                        {
                            CodexErr::UnexpectedStatus(response).with_subreason(Some(
                                CodexErrorSubreason::RequestAuthorizationDenied,
                            ))
                        }
                        _ => CodexErr::UnexpectedStatus(response),
                    }
                }
            }
            TransportError::RetryLimit => CodexErr::RetryLimit(RetryLimitReachedError {
                status: http::StatusCode::INTERNAL_SERVER_ERROR,
                request_id: None,
            }),
            TransportError::Timeout => CodexErr::RequestTimeout,
            TransportError::Policy(denied) => CodexErr::Fatal(denied.to_string()),
            TransportError::Connection(source) => {
                CodexErr::ConnectionFailed(ConnectionFailedError { source })
            }
            TransportError::Network(msg) | TransportError::Build(msg) => CodexErr::Stream(msg),
            error @ TransportError::ResponseTooLarge { .. } => {
                CodexErr::InvalidRequest(error.to_string())
            }
        },
        ApiError::RateLimit(msg) => CodexErr::Stream(msg),
    }
}

fn server_disables_retry(headers: &HeaderMap) -> bool {
    headers
        .get("x-should-retry")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("false"))
}

fn map_provider_media_error(kind: ProviderMediaErrorKind, message: String) -> CodexErr {
    match kind {
        ProviderMediaErrorKind::InvalidImage
        | ProviderMediaErrorKind::ImageTooLarge
        | ProviderMediaErrorKind::ImageDimensionsTooLarge => CodexErr::InvalidImageRequest(),
        ProviderMediaErrorKind::RequestTooLarge
        | ProviderMediaErrorKind::DocumentTooLarge
        | ProviderMediaErrorKind::InvalidDocument
        | ProviderMediaErrorKind::PasswordProtectedDocument => CodexErr::InvalidRequest(message),
    }
}

fn provider_stream_error_message(kind: ProviderStreamErrorKind, message: &str) -> String {
    format!("{kind}: {message}")
}

const INVALID_PROMPT_ERROR_CODE: &str = "invalid_prompt";
const INVALID_PROMPT_FALLBACK_MESSAGE: &str = "Invalid request.";
const CYBER_POLICY_ERROR_CODE: &str = "cyber_policy";
const CYBER_POLICY_FALLBACK_MESSAGE: &str =
    "This request has been flagged for possible cybersecurity risk.";
const BIO_POLICY_ERROR_CODE: &str = "bio_policy";
const BIO_POLICY_FALLBACK_MESSAGE: &str = "This content was flagged for possible biological risk.";
const MISALIGNMENT_POLICY_VIOLATION_ERROR_CODE: &str = "misalignment_policy_violation";
const MISALIGNMENT_POLICY_VIOLATION_FALLBACK_MESSAGE: &str =
    "This request was blocked due to a misalignment policy violation.";
const CLOUDFLARE_BLOCKED_MESSAGE: &str =
    "Access blocked by Cloudflare. This usually happens when connecting from a restricted region";

#[cfg(test)]
#[path = "api_bridge_tests.rs"]
mod tests;

fn is_context_window_http_error(status: http::StatusCode, body: &str) -> bool {
    if status != http::StatusCode::BAD_REQUEST {
        return false;
    }
    if let Ok(parsed) = serde_json::from_str::<Value>(body) {
        let code = parsed
            .get("error")
            .and_then(|error| error.get("code"))
            .and_then(Value::as_str)
            .or_else(|| parsed.get("code").and_then(Value::as_str));
        if matches!(
            code,
            Some("context_length_exceeded" | "model_context_window_exceeded")
        ) {
            return true;
        }
        let message = parsed
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str)
            .unwrap_or(body);
        if is_context_window_error_message(message) {
            return true;
        }
    }
    is_context_window_error_message(body)
}

fn is_context_window_error_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    let mentions_window = lower.contains("maximum context length")
        || lower.contains("context length")
        || lower.contains("context window");
    let mentions_overflow = lower.contains("exceed")
        || lower.contains("too large")
        || lower.contains("however, you requested");
    mentions_window && mentions_overflow
}

fn api_error_user_message(status: http::StatusCode, body: &str) -> Option<String> {
    if status == http::StatusCode::FORBIDDEN
        && body.contains("Cloudflare")
        && body.contains("blocked")
    {
        Some(format!("{CLOUDFLARE_BLOCKED_MESSAGE} (status {status})"))
    } else {
        None
    }
}

fn extract_x_error_json_code(headers: &CodexHeaderMap) -> Option<String> {
    let encoded = headers.encoded_error_json()?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    let parsed = serde_json::from_slice::<Value>(&decoded).ok()?;
    parsed
        .get("error")
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

#[derive(Debug, Deserialize)]
struct UsageLimitMetadata {
    plan_type: Option<PlanType>,
    resets_at: Option<i64>,
    limit_window_minutes: Option<Value>,
}
