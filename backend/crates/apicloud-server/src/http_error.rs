use apicloud_core::error::{AppError, ErrorPhase};
use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{FromRequest, FromRequestParts, Path, Query, Request};
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::de::DeserializeOwned;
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
                    // R2-220: `user_safe_message()` preserves already-sanitized 4xx upstream errors
                    // (e.g. context_length_exceeded / content_policy / invalid_request) while masking 5xx/internal.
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

/// Unified JSON extractor returning sanitized JSON error envelopes instead of plain-text serde errors (R2-198).
pub struct AppJson<T>(pub T);

impl<S, T> FromRequest<S> for AppJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = HttpError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(val)) => Ok(Self(val)),
            Err(rej) => {
                let (code, msg) = match rej {
                    JsonRejection::MissingJsonContentType(_) => (
                        "INVALID_CONTENT_TYPE",
                        "Expected request header Content-Type: application/json",
                    ),
                    JsonRejection::BytesRejection(_) => (
                        "PAYLOAD_TOO_LARGE",
                        "Request body could not be read or exceeded size limit",
                    ),
                    _ => ("INVALID_JSON", "Malformed or invalid JSON request payload"),
                };
                Err(HttpError(AppError::bad_request(code, msg)))
            }
        }
    }
}

/// Unified Query extractor returning sanitized JSON error envelopes (R2-198).
pub struct AppQuery<T>(pub T);

impl<S, T> FromRequestParts<S> for AppQuery<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = HttpError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        match Query::<T>::from_request_parts(parts, state).await {
            Ok(Query(val)) => Ok(Self(val)),
            Err(_rej) => {
                let _: QueryRejection = _rej;
                Err(HttpError(AppError::bad_request(
                    "INVALID_QUERY_PARAMS",
                    "Invalid query parameters",
                )))
            }
        }
    }
}

/// Unified Path extractor returning sanitized JSON error envelopes (R2-198).
pub struct AppPath<T>(pub T);

impl<S, T> FromRequestParts<S> for AppPath<T>
where
    S: Send + Sync,
    T: DeserializeOwned + Send,
{
    type Rejection = HttpError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        match Path::<T>::from_request_parts(parts, state).await {
            Ok(Path(val)) => Ok(Self(val)),
            Err(_rej) => {
                let _: PathRejection = _rej;
                Err(HttpError(AppError::bad_request(
                    "INVALID_PATH_PARAMS",
                    "Invalid path parameter",
                )))
            }
        }
    }
}
