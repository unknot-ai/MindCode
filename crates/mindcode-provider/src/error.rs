use mindcode_core::{AgentError, ErrorCode};
use serde_json::Value;
use std::fmt;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    Transport,
    Authentication,
    PermissionDenied,
    RateLimited,
    QuotaExhausted,
    ContextLengthExceeded,
    ModelNotFound,
    ContentFiltered,
    InvalidRequest,
    Upstream,
    /// The response violated the protocol or could not be understood.
    Protocol,
}

impl ErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Transport => "transport",
            Self::Authentication => "authentication",
            Self::PermissionDenied => "permission_denied",
            Self::RateLimited => "rate_limited",
            Self::QuotaExhausted => "quota_exhausted",
            Self::ContextLengthExceeded => "context_length_exceeded",
            Self::ModelNotFound => "model_not_found",
            Self::ContentFiltered => "content_filtered",
            Self::InvalidRequest => "invalid_request",
            Self::Upstream => "upstream",
            Self::Protocol => "protocol",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProviderError {
    pub kind: ErrorKind,
    pub status: Option<u16>,
    pub message: String,
    /// Whether repeating the same request may succeed.
    pub retryable: bool,
    /// Server hint; a lower bound for the next attempt.
    pub retry_after: Option<Duration>,
}

impl fmt::Display for ProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.status {
            Some(status) => write!(
                f,
                "{} (HTTP {status}): {}",
                self.kind.as_str(),
                self.message
            ),
            None => write!(f, "{}: {}", self.kind.as_str(), self.message),
        }
    }
}

impl std::error::Error for ProviderError {}

impl From<ProviderError> for AgentError {
    fn from(error: ProviderError) -> Self {
        let code = match error.kind {
            ErrorKind::ContextLengthExceeded => ErrorCode::ContextLengthExceeded,
            ErrorKind::Protocol => ErrorCode::InvalidDecision,
            _ => ErrorCode::ProviderError,
        };
        AgentError::new(code, error.to_string()).with_reason(error.kind.as_str())
    }
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.trim())
}

fn retry_after(headers: &[(String, String)]) -> Option<Duration> {
    for (name, scale) in [("retry-after-ms", 0.001), ("retry-after", 1.0)] {
        let seconds = header(headers, name).and_then(|value| value.parse::<f64>().ok());
        if let Some(seconds) = seconds.filter(|s| s.is_finite() && *s >= 0.0) {
            return Duration::try_from_secs_f64(seconds * scale).ok();
        }
    }
    None
}

/// Single line, printable, at most 500 characters.
fn tidy(message: &str) -> String {
    let printable: String = message
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let text = printable.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() > 500 {
        text.chars().take(499).chain(['…']).collect()
    } else {
        text
    }
}

fn response_problem(error: &Value) -> Option<(ErrorKind, bool, &str)> {
    ["code", "type"].into_iter().find_map(|field| {
        let tag = error.get(field)?.as_str()?;
        let (kind, retryable) = match tag {
            "usage_limit_reached"
            | "insufficient_quota"
            | "credit_balance_exhausted"
            | "organization_spend_limit_exceeded"
            | "project_spend_limit_exceeded" => (ErrorKind::QuotaExhausted, false),
            "usage_not_included" => (ErrorKind::PermissionDenied, false),
            "invalid_prompt" => (ErrorKind::InvalidRequest, false),
            "rate_limit_exceeded" | "slow_down" => (ErrorKind::RateLimited, true),
            "server_is_overloaded" | "policy_capacity_unavailable" => (ErrorKind::Upstream, true),
            _ => return None,
        };
        Some((kind, retryable, tag))
    })
}

fn problem_message(error: &Value, fallback: String) -> String {
    let mut message = error
        .get("message")
        .or_else(|| error.get("detail"))
        .and_then(Value::as_str)
        .map(tidy)
        .filter(|text| !text.is_empty())
        .unwrap_or(fallback);
    if let Some((_, _, code)) = response_problem(error) {
        message.push_str(&format!(" [{code}]"));
        if let Some(param) = error.get("param").and_then(Value::as_str) {
            message.push_str(&format!(" (parameter: {})", tidy(param)));
        }
    }
    message
}

impl ProviderError {
    pub(crate) fn authentication(error: mindcode_auth::AuthError) -> Self {
        Self {
            kind: if error.retryable {
                ErrorKind::Transport
            } else {
                ErrorKind::Authentication
            },
            status: None,
            message: tidy(&error.message),
            retryable: error.retryable,
            retry_after: None,
        }
    }

    pub fn transport(message: impl fmt::Display) -> Self {
        Self {
            kind: ErrorKind::Transport,
            status: None,
            message: tidy(&message.to_string()),
            retryable: true,
            retry_after: None,
        }
    }

    pub fn protocol(message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Protocol,
            status: None,
            message: message.into(),
            retryable: false,
            retry_after: None,
        }
    }

    /// An error object the service sent inside an otherwise successful stream.
    pub fn in_stream(error: &Value) -> Self {
        let context_overflow = ["code", "type"].into_iter().any(|field| {
            error.get(field).and_then(Value::as_str) == Some("context_length_exceeded")
        });
        let specific = response_problem(error);
        let message = problem_message(error, "the service reported an error".to_string());
        Self {
            kind: if let Some((kind, _, _)) = specific {
                kind
            } else if context_overflow {
                ErrorKind::ContextLengthExceeded
            } else {
                ErrorKind::Upstream
            },
            status: None,
            message,
            retryable: specific.map_or(!context_overflow, |(_, retryable, _)| retryable),
            retry_after: None,
        }
    }

    /// Classifies an HTTP error response.
    pub fn from_response(status: u16, headers: &[(String, String)], body: &str) -> Self {
        let body: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        let error = body.get("error").unwrap_or(&body);
        let mut kind = match status {
            401 => ErrorKind::Authentication,
            403 => ErrorKind::PermissionDenied,
            429 => ErrorKind::RateLimited,
            500.. => ErrorKind::Upstream,
            _ => ErrorKind::InvalidRequest,
        };
        let hint = header(headers, "x-should-retry");
        let mut retryable = hint != Some("false")
            && (matches!(status, 408 | 429 | 500 | 502 | 503 | 504)
                || (status == 409 && hint == Some("true")));

        let tags = [error.get("code"), error.get("type")].map(|v| v.and_then(Value::as_str));
        let specific = tags.into_iter().flatten().find_map(|tag| match tag {
            "insufficient_quota" if matches!(status, 402 | 429) => Some(ErrorKind::QuotaExhausted),
            "model_not_found" if matches!(status, 400 | 404) => Some(ErrorKind::ModelNotFound),
            "context_length_exceeded" if matches!(status, 400 | 413 | 422) => {
                Some(ErrorKind::ContextLengthExceeded)
            }
            "content_filter" | "content_policy_violation" if matches!(status, 400 | 422) => {
                Some(ErrorKind::ContentFiltered)
            }
            _ => None,
        });
        if let Some(specific) = specific {
            kind = specific;
            retryable = false;
        }
        if let Some((specific, can_retry, _)) = response_problem(error) {
            kind = specific;
            retryable = can_retry && hint != Some("false");
        }

        let mut message = problem_message(error, format!("request failed with HTTP {status}"));
        if let Some(request_id) = header(headers, "x-request-id").filter(|id| !id.is_empty()) {
            message.push_str(&format!(" (request: {})", tidy(request_id)));
        }
        Self {
            kind,
            status: Some(status),
            message,
            retryable,
            retry_after: retry_after(headers),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn classifies_status_and_retry_hints() {
        let limited = ProviderError::from_response(
            429,
            &headers(&[("Retry-After", "7")]),
            r#"{"error":{"message":"slow\ndown"}}"#,
        );
        assert_eq!(limited.kind, ErrorKind::RateLimited);
        assert!(limited.retryable);
        assert_eq!(limited.retry_after, Some(Duration::from_secs(7)));
        assert_eq!(limited.message, "slow down");

        let millis = ProviderError::from_response(503, &headers(&[("retry-after-ms", "250")]), "");
        assert_eq!(millis.kind, ErrorKind::Upstream);
        assert_eq!(millis.retry_after, Some(Duration::from_millis(250)));
        assert_eq!(millis.message, "request failed with HTTP 503");

        let no_retry =
            ProviderError::from_response(500, &headers(&[("x-should-retry", "false")]), "");
        assert!(!no_retry.retryable);

        let auth = ProviderError::from_response(401, &[], "not json");
        assert_eq!(auth.kind, ErrorKind::Authentication);
        assert!(!auth.retryable);
    }

    #[test]
    fn codex_errors_keep_the_same_recovery_before_and_during_streams() {
        for (code, status, kind, retryable) in [
            ("usage_limit_reached", 429, ErrorKind::QuotaExhausted, false),
            ("insufficient_quota", 429, ErrorKind::QuotaExhausted, false),
            (
                "credit_balance_exhausted",
                429,
                ErrorKind::QuotaExhausted,
                false,
            ),
            (
                "organization_spend_limit_exceeded",
                429,
                ErrorKind::QuotaExhausted,
                false,
            ),
            (
                "project_spend_limit_exceeded",
                429,
                ErrorKind::QuotaExhausted,
                false,
            ),
            (
                "usage_not_included",
                403,
                ErrorKind::PermissionDenied,
                false,
            ),
            ("invalid_prompt", 400, ErrorKind::InvalidRequest, false),
            ("rate_limit_exceeded", 429, ErrorKind::RateLimited, true),
            ("slow_down", 429, ErrorKind::RateLimited, true),
            ("server_is_overloaded", 503, ErrorKind::Upstream, true),
            (
                "policy_capacity_unavailable",
                503,
                ErrorKind::Upstream,
                true,
            ),
        ] {
            let object =
                serde_json::json!({"code":code,"message":"upstream detail","param":"tools"});
            let http = ProviderError::from_response(
                status,
                &headers(&[("x-request-id", "req-123")]),
                &serde_json::json!({"error":object}).to_string(),
            );
            let stream = ProviderError::in_stream(&object);
            for error in [&http, &stream] {
                assert_eq!(error.kind, kind, "{code}");
                assert_eq!(error.retryable, retryable, "{code}");
                assert!(error.message.contains(code));
                assert!(error.message.contains("tools"));
            }
            assert_eq!(http.status, Some(status));
            assert!(http.message.contains("req-123"));
        }
        let admission =
            ProviderError::from_response(503, &[], r#"{"detail":"direct routing unavailable"}"#);
        assert_eq!(admission.message, "direct routing unavailable");
        assert!(admission.retryable);
    }

    #[test]
    fn structured_problems_are_final() {
        let quota = ProviderError::from_response(
            429,
            &[],
            r#"{"error":{"type":"insufficient_quota","message":"no credit"}}"#,
        );
        assert_eq!(quota.kind, ErrorKind::QuotaExhausted);
        assert!(!quota.retryable);

        let context = ProviderError::from_response(
            400,
            &[],
            r#"{"error":{"code":"context_length_exceeded","message":"too long"}}"#,
        );
        assert_eq!(context.kind, ErrorKind::ContextLengthExceeded);
        let agent: AgentError = context.into();
        assert_eq!(agent.code, ErrorCode::ContextLengthExceeded);
        assert_eq!(agent.reason.as_deref(), Some("context_length_exceeded"));
    }

    #[test]
    fn context_overflow_requires_an_explicit_provider_code() {
        for field in ["code", "type"] {
            let body =
                serde_json::json!({ field: "context_length_exceeded", "message": "too long" });
            let stream = ProviderError::in_stream(&body);
            assert_eq!(stream.kind, ErrorKind::ContextLengthExceeded);
            assert!(!stream.retryable);
            let agent: AgentError = stream.into();
            assert_eq!(agent.code, ErrorCode::ContextLengthExceeded);

            for status in [400, 413, 422] {
                let http = ProviderError::from_response(status, &[], &body.to_string());
                assert_eq!(http.kind, ErrorKind::ContextLengthExceeded);
                assert!(!http.retryable);
            }
        }

        for body in [
            "context_length_exceeded",
            r#"{"error":{"code":"invalid_request_error","message":"context_length_exceeded"}}"#,
            "<html>Bad request</html>",
        ] {
            let error = ProviderError::from_response(400, &[], body);
            assert_eq!(error.kind, ErrorKind::InvalidRequest);
            let agent: AgentError = error.into();
            assert_eq!(agent.code, ErrorCode::ProviderError);
        }
        let stream = ProviderError::in_stream(&serde_json::json!({
            "code": "invalid_request_error", "message": "context_length_exceeded"
        }));
        assert_eq!(stream.kind, ErrorKind::Upstream);
        assert!(stream.retryable);
        let protocol: AgentError = ProviderError::protocol("context_length_exceeded").into();
        assert_eq!(protocol.code, ErrorCode::InvalidDecision);
    }
}
