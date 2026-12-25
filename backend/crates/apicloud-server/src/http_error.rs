use apicloud_core::error::{AppError, ErrorPhase};
use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::json;

pub struct HttpError(pub AppError);

impl From<AppError> for HttpError {
    fn from(e: AppError) -> Self {
        Self(e)
    }
}

impl IntoResponse for HttpError {
    fn into_response(self) -> Response {
        match &self.0 {
            AppError::Api {
                status,
                code,
                error_type,
                message,
                phase,
                retry_after,
                ..
            } => {
                let st = StatusCode::from_u16(*status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                let safe_msg = if *phase == ErrorPhase::Client {
                    message.clone()
                } else {
                    tracing::warn!(
                        code = %code,
                        status = *status,
                        phase = %phase.as_str(),
                        raw_message = %message.chars().take(240).collect::<String>(),
                        "Sanitized non-client API error response"
                    );
                    self.0.user_safe_message()
                };
                let body = Json(json!({
                    "error": {
                        "message": safe_msg,
                        "type": error_type,
                        "code": code,
                    }
                }));
                let mut resp = (st, body).into_response();
                if let Some(ra) = retry_after
                    && let Ok(val) = HeaderValue::from_str(&ra.to_string())
                {
                    resp.headers_mut().insert(header::RETRY_AFTER, val);
                }
                resp
            }
            AppError::Database(msg) => {
                tracing::error!("Database error: {msg}");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({
                        "error": {
                            "message": "Internal database error",
                            "type": "api_error",
                            "code": "DATABASE_ERROR"
                        }
                    })),
                )
                    .into_response()
            }
            AppError::Redis(msg) => {
                tracing::error!("Redis error: {msg}");
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({
                        "error": {
                            "message": "Cache service temporarily unavailable",
                            "type": "api_error",
                            "code": "REDIS_ERROR"
                        }
                    })),
                )
                    .into_response()
            }
            AppError::Internal(err) => {
                tracing::error!("Internal error: {err:?}");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({
                        "error": {
                            "message": "Internal server error",
                            "type": "api_error",
                            "code": "INTERNAL_ERROR"
                        }
                    })),
                )
                    .into_response()
            }
        }
    }
}

pub type ApiResult<T> = Result<T, HttpError>;
