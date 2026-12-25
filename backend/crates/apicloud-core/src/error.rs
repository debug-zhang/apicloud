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
            Self::Upstream5xx | Self::TransportOrStream | Self::Timeout => "upstream",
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
                    ErrorCategory::RateOrCapacity => {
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
