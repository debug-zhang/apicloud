use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorPhase {
    Routing,
    Upstream,
    Client,
    Internal,
}

impl ErrorPhase {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Routing => "routing",
            Self::Upstream => "upstream",
            Self::Client => "client",
            Self::Internal => "internal",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCategory {
    ContentPolicy,
    Authentication,
    ContextLimit,
    InvalidRequest,
    ModelUnsupported,
    GroupAccess,
    QuotaOrBalance,
    AccountPoolUnavailable,
    RateOrCapacity,
    CapacityShed,
    Timeout,
    TransportOrStream,
    UpstreamForbidden,
    NotFound,
    ClientCancelled,
    Upstream5xx,
    Internal,
    Other,
}

impl ErrorCategory {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ContentPolicy => "content_policy",
            Self::Authentication => "authentication",
            Self::ContextLimit => "context_limit",
            Self::InvalidRequest => "invalid_request",
            Self::ModelUnsupported => "model_unsupported",
            Self::GroupAccess => "group_access",
            Self::QuotaOrBalance => "quota_or_balance",
            Self::AccountPoolUnavailable => "account_pool_unavailable",
            Self::RateOrCapacity => "rate_or_capacity",
            Self::CapacityShed => "capacity_shed",
            Self::Timeout => "timeout",
            Self::TransportOrStream => "transport_or_stream",
            Self::UpstreamForbidden => "upstream_forbidden",
            Self::NotFound => "not_found",
            Self::ClientCancelled => "client_cancelled",
            Self::Upstream5xx => "upstream_5xx",
            Self::Internal => "internal",
            Self::Other => "other",
        }
    }

    /// Strict user-safe category mapping (matches status-work 9 safe buckets)
    pub fn user_safe_category(&self) -> &'static str {
        match self {
            Self::Authentication | Self::GroupAccess | Self::UpstreamForbidden => "auth",
            Self::AccountPoolUnavailable => "service_unavailable",
            Self::Upstream5xx | Self::TransportOrStream | Self::Timeout | Self::CapacityShed => {
                "upstream"
            }
            Self::Internal => "internal",
            Self::RateOrCapacity => "rate_limit",
            Self::QuotaOrBalance => "quota",
            Self::InvalidRequest | Self::ContextLimit | Self::ModelUnsupported | Self::NotFound => {
                "invalid_request"
            }
            Self::ContentPolicy => "content_policy",
            Self::ClientCancelled | Self::Other => "other",
        }
    }
}

#[derive(Debug, Error)]
pub enum AppError {
    #[error("{message}")]
    Api {
        status: u16,
        code: String,
        error_type: String,
        message: String,
        phase: ErrorPhase,
        category: ErrorCategory,
        retry_after: Option<u64>,
    },
    #[error("Database error: {0}")]
    Database(String),
    #[error("Redis error: {0}")]
    Redis(String),
    #[error("Internal error: {0}")]
    Internal(#[from] anyhow::Error),
}

impl AppError {
    pub fn bad_request(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Api {
            status: 400,
            code: code.into(),
            error_type: "invalid_request_error".into(),
            message: message.into(),
            phase: ErrorPhase::Client,
            category: ErrorCategory::InvalidRequest,
            retry_after: None,
        }
    }

    pub fn unauthorized(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Api {
            status: 401,
            code: code.into(),
            error_type: "authentication_error".into(),
            message: message.into(),
            phase: ErrorPhase::Client,
            category: ErrorCategory::Authentication,
            retry_after: None,
        }
    }

    pub fn forbidden(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Api {
            status: 403,
            code: code.into(),
            error_type: "permission_error".into(),
            message: message.into(),
            phase: ErrorPhase::Client,
            category: ErrorCategory::GroupAccess,
            retry_after: None,
        }
    }

    pub fn not_found(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Api {
            status: 404,
            code: code.into(),
            error_type: "not_found_error".into(),
            message: message.into(),
            phase: ErrorPhase::Client,
            category: ErrorCategory::NotFound,
            retry_after: None,
        }
    }

    pub fn conflict(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Api {
            status: 409,
            code: code.into(),
            error_type: "conflict_error".into(),
            message: message.into(),
            phase: ErrorPhase::Client,
            category: ErrorCategory::InvalidRequest,
            retry_after: None,
        }
    }

    pub fn payload_too_large(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Api {
            status: 413,
            code: code.into(),
            error_type: "invalid_request_error".into(),
            message: message.into(),
            phase: ErrorPhase::Client,
            category: ErrorCategory::InvalidRequest,
            retry_after: None,
        }
    }

    pub fn unsupported_media_type(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Api {
            status: 415,
            code: code.into(),
            error_type: "invalid_request_error".into(),
            message: message.into(),
            phase: ErrorPhase::Client,
            category: ErrorCategory::InvalidRequest,
            retry_after: None,
        }
    }

    pub fn quota_exceeded(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Api {
            status: 429,
            code: code.into(),
            error_type: "insufficient_quota".into(),
            message: message.into(),
            phase: ErrorPhase::Client,
            category: ErrorCategory::QuotaOrBalance,
            retry_after: None,
        }
    }

    pub fn rate_limited(
        code: impl Into<String>,
        message: impl Into<String>,
        retry_after: Option<u64>,
    ) -> Self {
        Self::Api {
            status: 429,
            code: code.into(),
            error_type: "rate_limit_error".into(),
            message: message.into(),
            phase: ErrorPhase::Client,
            category: ErrorCategory::RateOrCapacity,
            retry_after,
        }
    }

    pub fn upstream_rate_limited(
        code: impl Into<String>,
        message: impl Into<String>,
        retry_after: Option<u64>,
    ) -> Self {
        Self::Api {
            status: 429,
            code: code.into(),
            error_type: "rate_limit_error".into(),
            message: message.into(),
            phase: ErrorPhase::Upstream,
            category: ErrorCategory::RateOrCapacity,
            retry_after,
        }
    }

    pub fn service_unavailable(
        phase: ErrorPhase,
        code: impl Into<String>,
        message: impl Into<String>,
        retry_after: Option<u64>,
    ) -> Self {
        let category = match phase {
            ErrorPhase::Routing => ErrorCategory::AccountPoolUnavailable,
            ErrorPhase::Upstream => ErrorCategory::RateOrCapacity,
            _ => ErrorCategory::Internal,
        };
        Self::Api {
            status: 503,
            code: code.into(),
            error_type: "api_error".into(),
            message: message.into(),
            phase,
            category,
            retry_after,
        }
    }

    pub fn upstream_service_unavailable(
        code: impl Into<String>,
        message: impl Into<String>,
        category: ErrorCategory,
        retry_after: Option<u64>,
    ) -> Self {
        Self::Api {
            status: 503,
            code: code.into(),
            error_type: "api_error".into(),
            message: message.into(),
            phase: ErrorPhase::Upstream,
            category,
            retry_after,
        }
    }

    pub fn bad_gateway(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Api {
            status: 502,
            code: code.into(),
            error_type: "api_error".into(),
            message: message.into(),
            phase: ErrorPhase::Upstream,
            category: ErrorCategory::Upstream5xx,
            retry_after: None,
        }
    }

    pub fn gateway_timeout(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Api {
            status: 504,
            code: code.into(),
            error_type: "api_error".into(),
            message: message.into(),
            phase: ErrorPhase::Upstream,
            category: ErrorCategory::Timeout,
            retry_after: Some(5),
        }
    }

    pub fn status_code(&self) -> u16 {
        match self {
            Self::Api { status, .. } => *status,
            Self::Redis(_) => 503,
            Self::Database(_) | Self::Internal(_) => 500,
        }
    }

    /// Strict user-safe error summary that NEVER leaks upstream account IDs, emails, proxies, or raw stack traces.
    pub fn user_safe_message(&self) -> String {
        match self {
            Self::Api {
                phase,
                category,
                message,
                ..
            } => match phase {
                ErrorPhase::Client => message.clone(),
                ErrorPhase::Routing => "Service temporarily unavailable".to_string(),
                ErrorPhase::Upstream => match category {
                    ErrorCategory::RateOrCapacity | ErrorCategory::CapacityShed => {
                        "Upstream capacity is temporarily busy, please retry shortly".to_string()
                    }
                    ErrorCategory::Timeout => "Upstream request timed out".to_string(),
                    // R2-220: Preserve already-sanitized 4xx client/context/policy/model/not-found errors
                    // so Codex CLI can react to `context_length_exceeded` and trigger `/v1/responses/compact`.
                    ErrorCategory::InvalidRequest
                    | ErrorCategory::ContextLimit
                    | ErrorCategory::ContentPolicy
                    | ErrorCategory::ModelUnsupported
                    | ErrorCategory::NotFound => {
                        if !message.trim().is_empty() {
                            message.clone()
                        } else {
                            match category {
                                ErrorCategory::ContentPolicy => {
                                    "Request rejected by content safety policy".to_string()
                                }
                                ErrorCategory::ContextLimit => {
                                    "Request exceeds model context limit".to_string()
                                }
                                ErrorCategory::ModelUnsupported => {
                                    "Requested model is not supported".to_string()
                                }
                                _ => "Upstream rejected the request".to_string(),
                            }
                        }
                    }
                    _ => "Upstream service error".to_string(),
                },
                ErrorPhase::Internal => "Internal gateway error".to_string(),
            },
            Self::Redis(_) => "Cache service temporarily unavailable".to_string(),
            Self::Database(_) | Self::Internal(_) => "Internal gateway error".to_string(),
        }
    }
}

pub type AppResult<T> = Result<T, AppError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_error_phase_and_category_all_variants() {
        let phases = [
            (ErrorPhase::Routing, "routing"),
            (ErrorPhase::Upstream, "upstream"),
            (ErrorPhase::Client, "client"),
            (ErrorPhase::Internal, "internal"),
        ];
        for (p, s) in phases {
            assert_eq!(p.as_str(), s);
            let j = serde_json::to_string(&p).unwrap();
            assert_eq!(j, format!("\"{s}\""));
            assert_eq!(serde_json::from_str::<ErrorPhase>(&j).unwrap(), p);
        }

        let categories = [
            (ErrorCategory::ContentPolicy, "content_policy", "content_policy"),
            (ErrorCategory::Authentication, "authentication", "auth"),
            (ErrorCategory::ContextLimit, "context_limit", "invalid_request"),
            (ErrorCategory::InvalidRequest, "invalid_request", "invalid_request"),
            (ErrorCategory::ModelUnsupported, "model_unsupported", "invalid_request"),
            (ErrorCategory::GroupAccess, "group_access", "auth"),
            (ErrorCategory::QuotaOrBalance, "quota_or_balance", "quota"),
            (ErrorCategory::AccountPoolUnavailable, "account_pool_unavailable", "service_unavailable"),
            (ErrorCategory::RateOrCapacity, "rate_or_capacity", "rate_limit"),
            (ErrorCategory::CapacityShed, "capacity_shed", "upstream"),
            (ErrorCategory::Timeout, "timeout", "upstream"),
            (ErrorCategory::TransportOrStream, "transport_or_stream", "upstream"),
            (ErrorCategory::UpstreamForbidden, "upstream_forbidden", "auth"),
            (ErrorCategory::NotFound, "not_found", "invalid_request"),
            (ErrorCategory::ClientCancelled, "client_cancelled", "other"),
            (ErrorCategory::Upstream5xx, "upstream_5xx", "upstream"),
            (ErrorCategory::Internal, "internal", "internal"),
            (ErrorCategory::Other, "other", "other"),
        ];
        for (cat, name, safe_bucket) in categories {
            assert_eq!(cat.as_str(), name);
            assert_eq!(cat.user_safe_category(), safe_bucket);
            let j = serde_json::to_string(&cat).unwrap();
            let expected_serde = if cat == ErrorCategory::Upstream5xx {
                "\"upstream5xx\"".to_string()
            } else {
                format!("\"{name}\"")
            };
            assert_eq!(j, expected_serde);
            assert_eq!(serde_json::from_str::<ErrorCategory>(&j).unwrap(), cat);
        }
    }

    #[test]
    fn test_app_error_constructors_status_display_and_safe_messages() {
        let e400 = AppError::bad_request("BAD", "bad param");
        assert_eq!(e400.status_code(), 400);
        assert_eq!(e400.to_string(), "bad param");
        assert_eq!(e400.user_safe_message(), "bad param");

        let e401 = AppError::unauthorized("UNAUTH", "invalid token");
        assert_eq!(e401.status_code(), 401);
        assert_eq!(e401.user_safe_message(), "invalid token");

        let e403 = AppError::forbidden("FORB", "denied");
        assert_eq!(e403.status_code(), 403);
        assert_eq!(e403.user_safe_message(), "denied");

        let e404 = AppError::not_found("NF", "missing");
        assert_eq!(e404.status_code(), 404);
        assert_eq!(e404.user_safe_message(), "missing");

        let e409 = AppError::conflict("CONF", "duplicate");
        assert_eq!(e409.status_code(), 409);
        assert_eq!(e409.user_safe_message(), "duplicate");

        let e413 = AppError::payload_too_large("PAYLOAD_TOO_LARGE", "body too big");
        assert_eq!(e413.status_code(), 413);
        assert_eq!(e413.user_safe_message(), "body too big");

        let e415 = AppError::unsupported_media_type("UNSUPPORTED_CONTENT_ENCODING", "bad encoding");
        assert_eq!(e415.status_code(), 415);
        assert_eq!(e415.user_safe_message(), "bad encoding");

        let e429q = AppError::quota_exceeded("QUOTA", "out of quota");
        assert_eq!(e429q.status_code(), 429);
        assert_eq!(e429q.user_safe_message(), "out of quota");

        let e429r = AppError::rate_limited("RL", "too fast", Some(12));
        assert_eq!(e429r.status_code(), 429);
        assert_eq!(e429r.user_safe_message(), "too fast");
        assert!(matches!(e429r, AppError::Api { retry_after: Some(12), .. }));

        // service_unavailable maps phase -> category and hides internal detail
        let s_route = AppError::service_unavailable(
            ErrorPhase::Routing,
            "NO_ACC",
            "internal proxy 10.0.0.1 failed",
            Some(5),
        );
        assert_eq!(s_route.status_code(), 503);
        assert_eq!(s_route.user_safe_message(), "Service temporarily unavailable");
        assert!(!s_route.user_safe_message().contains("10.0.0.1"));
        assert!(matches!(
            s_route,
            AppError::Api { category: ErrorCategory::AccountPoolUnavailable, .. }
        ));

        let s_up = AppError::service_unavailable(ErrorPhase::Upstream, "BUSY", "secret acc#9", Some(3));
        assert_eq!(s_up.status_code(), 503);
        assert_eq!(
            s_up.user_safe_message(),
            "Upstream capacity is temporarily busy, please retry shortly"
        );
        assert!(matches!(
            s_up,
            AppError::Api { category: ErrorCategory::RateOrCapacity, .. }
        ));

        let s_int = AppError::service_unavailable(ErrorPhase::Internal, "MEM", "secret stack", None);
        assert_eq!(s_int.status_code(), 503);
        assert_eq!(s_int.user_safe_message(), "Internal gateway error");
        assert!(matches!(
            s_int,
            AppError::Api { category: ErrorCategory::Internal, .. }
        ));

        // Upstream-specific constructors preserve ErrorPhase::Upstream and exact category
        let up_cs = AppError::upstream_service_unavailable(
            "UPSTREAM_CAPACITY_SHED",
            "secret proxy 10.0.0.2 busy",
            ErrorCategory::CapacityShed,
            None,
        );
        assert_eq!(up_cs.status_code(), 503);
        assert_eq!(
            up_cs.user_safe_message(),
            "Upstream capacity is temporarily busy, please retry shortly"
        );
        assert!(!up_cs.user_safe_message().contains("10.0.0.2"));
        assert!(matches!(
            up_cs,
            AppError::Api {
                phase: ErrorPhase::Upstream,
                category: ErrorCategory::CapacityShed,
                retry_after: None,
                ..
            }
        ));

        let up_forb = AppError::upstream_service_unavailable(
            "UPSTREAM_FORBIDDEN",
            "org forbidden",
            ErrorCategory::UpstreamForbidden,
            Some(30),
        );
        assert_eq!(up_forb.status_code(), 503);
        assert_eq!(up_forb.user_safe_message(), "Upstream service error");
        assert!(matches!(
            up_forb,
            AppError::Api {
                phase: ErrorPhase::Upstream,
                category: ErrorCategory::UpstreamForbidden,
                retry_after: Some(30),
                ..
            }
        ));

        let up_rl = AppError::upstream_rate_limited(
            "UPSTREAM_RATE_LIMITED",
            "acc#7 hit 429",
            Some(60),
        );
        assert_eq!(up_rl.status_code(), 429);
        assert_eq!(
            up_rl.user_safe_message(),
            "Upstream capacity is temporarily busy, please retry shortly"
        );
        assert!(!up_rl.user_safe_message().contains("acc#7"));
        assert!(matches!(
            up_rl,
            AppError::Api {
                phase: ErrorPhase::Upstream,
                category: ErrorCategory::RateOrCapacity,
                retry_after: Some(60),
                ..
            }
        ));

        let e502 = AppError::bad_gateway("BG", "upstream raw secret");
        assert_eq!(e502.status_code(), 502);
        assert_eq!(e502.user_safe_message(), "Upstream service error");

        let e504 = AppError::gateway_timeout("GT", "socket 10.1.1.1 timed out");
        assert_eq!(e504.status_code(), 504);
        assert_eq!(e504.user_safe_message(), "Upstream request timed out");
        assert!(matches!(e504, AppError::Api { retry_after: Some(5), .. }));

        // Non-Api variants (F-087: Redis maps to 503; DB & Internal map to 500; zero leakage)
        let db_err = AppError::Database("pq: password leaked".into());
        assert_eq!(db_err.status_code(), 500);
        assert!(db_err.to_string().contains("Database error"));
        assert_eq!(db_err.user_safe_message(), "Internal gateway error");

        let redis_err = AppError::Redis("redis://:secret@127.0.0.1".into());
        assert_eq!(redis_err.status_code(), 503);
        assert!(redis_err.to_string().contains("Redis error"));
        assert_eq!(redis_err.user_safe_message(), "Cache service temporarily unavailable");

        let int_err: AppError = anyhow::anyhow!("internal secret trace").into();
        assert_eq!(int_err.status_code(), 500);
        assert!(int_err.to_string().contains("Internal error"));
        assert_eq!(int_err.user_safe_message(), "Internal gateway error");
    }

    #[test]
    fn test_upstream_4xx_safe_message_preservation_r2_220() {
        // R2-220: Sanitized 4xx client/context/policy/model/not-found upstream messages are preserved
        let mk_up = |category: ErrorCategory, msg: &str| AppError::Api {
            status: 400,
            code: "UPSTREAM_4XX".into(),
            error_type: "invalid_request_error".into(),
            message: msg.into(),
            phase: ErrorPhase::Upstream,
            category,
            retry_after: None,
        };

        assert_eq!(
            mk_up(ErrorCategory::ContextLimit, "context_length_exceeded: max 200k").user_safe_message(),
            "context_length_exceeded: max 200k"
        );
        assert_eq!(
            mk_up(ErrorCategory::ContentPolicy, "safety rejected").user_safe_message(),
            "safety rejected"
        );
        assert_eq!(
            mk_up(ErrorCategory::ModelUnsupported, "model foo unsupported").user_safe_message(),
            "model foo unsupported"
        );
        assert_eq!(
            mk_up(ErrorCategory::InvalidRequest, "bad param temperature").user_safe_message(),
            "bad param temperature"
        );
        assert_eq!(
            mk_up(ErrorCategory::NotFound, "response not found").user_safe_message(),
            "response not found"
        );

        // Blank message falls back to category-specific safe defaults
        assert_eq!(
            mk_up(ErrorCategory::ContentPolicy, "   ").user_safe_message(),
            "Request rejected by content safety policy"
        );
        assert_eq!(
            mk_up(ErrorCategory::ContextLimit, "").user_safe_message(),
            "Request exceeds model context limit"
        );
        assert_eq!(
            mk_up(ErrorCategory::ModelUnsupported, "").user_safe_message(),
            "Requested model is not supported"
        );
        assert_eq!(
            mk_up(ErrorCategory::InvalidRequest, " ").user_safe_message(),
            "Upstream rejected the request"
        );
        assert_eq!(
            mk_up(ErrorCategory::NotFound, "").user_safe_message(),
            "Upstream rejected the request"
        );

        // Non-4xx upstream categories (e.g. UpstreamForbidden, TransportOrStream) still return generic message
        assert_eq!(
            mk_up(ErrorCategory::UpstreamForbidden, "CF Ray 12345").user_safe_message(),
            "Upstream service error"
        );
        assert_eq!(
            mk_up(ErrorCategory::TransportOrStream, "reset by 10.0.0.1").user_safe_message(),
            "Upstream service error"
        );
    }
}
