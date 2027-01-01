use apicloud_core::error::{AppError, ErrorPhase};
use axum::Json;
use axum::body::Bytes;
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
            Err(rej) => match rej {
                JsonRejection::MissingJsonContentType(_) => Err(HttpError(AppError::bad_request(
                    "INVALID_CONTENT_TYPE",
                    "Expected request header Content-Type: application/json",
                ))),
                JsonRejection::BytesRejection(_) => Err(HttpError(AppError::bad_request(
                    "PAYLOAD_TOO_LARGE",
                    "Request body could not be read or exceeded size limit",
                ))),
                _ => Err(HttpError(AppError::bad_request(
                    "INVALID_JSON",
                    "Malformed or invalid JSON request payload",
                ))),
            },
        }
    }
}

/// Unified gateway raw-body extractor returning sanitized OpenAI JSON error envelopes
/// (`HTTP 413 PAYLOAD_TOO_LARGE`) instead of Axum's default plain-text `BytesRejection`
/// when chunked / HTTP/2 requests without `Content-Length` exceed `DefaultBodyLimit`.
pub struct GatewayBytes(pub Bytes);

impl<S> FromRequest<S> for GatewayBytes
where
    S: Send + Sync,
{
    type Rejection = HttpError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Bytes::from_request(req, state).await {
            Ok(bytes) => Ok(Self(bytes)),
            Err(rej) => {
                if rej.status() == StatusCode::PAYLOAD_TOO_LARGE {
                    Err(HttpError(AppError::payload_too_large(
                        "PAYLOAD_TOO_LARGE",
                        "Request body exceeds maximum allowed size",
                    )))
                } else {
                    Err(HttpError(AppError::bad_request(
                        "INVALID_REQUEST",
                        "Request body could not be read",
                    )))
                }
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

#[cfg(test)]
mod unit_tests {
    use super::*;
    use apicloud_core::error::ErrorCategory;
    use axum::Router;
    use axum::body::Body;
    use axum::extract::DefaultBodyLimit;
    use axum::http::Request;
    use axum::routing::{get, post};
    use serde::Deserialize;
    use tower::ServiceExt;

    async fn decode_response(resp: Response) -> (StatusCode, Option<String>, serde_json::Value) {
        let status = resp.status();
        let retry_after = resp
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .map(ToString::to_string);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        (status, retry_after, json)
    }

    #[tokio::test]
    async fn http_error_maps_all_app_error_variants_and_sanitizes_internal_details() {
        let _tracing_guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::WARN)
                .with_writer(std::io::sink)
                .finish(),
        );
        // 1. Client-phase errors preserve exact message
        let (st, ra, body) =
            decode_response(HttpError::from(AppError::bad_request("BAD_INPUT", "bad field")).into_response())
                .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(ra, None);
        assert_eq!(body["error"]["code"], "BAD_INPUT");
        assert_eq!(body["error"]["type"], "invalid_request_error");
        assert_eq!(body["error"]["message"], "bad field");

        let (st, _, body) =
            decode_response(HttpError(AppError::unauthorized("NO_AUTH", "token invalid")).into_response())
                .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["code"], "NO_AUTH");

        let (st, _, body) =
            decode_response(HttpError(AppError::forbidden("DENIED", "forbidden")).into_response())
                .await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        assert_eq!(body["error"]["code"], "DENIED");

        let (st, _, body) =
            decode_response(HttpError(AppError::not_found("MISSING", "not found")).into_response())
                .await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        assert_eq!(body["error"]["code"], "MISSING");

        let (st, _, body) =
            decode_response(HttpError(AppError::conflict("DUP", "already exists")).into_response())
                .await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert_eq!(body["error"]["code"], "DUP");

        let (st, ra, body) = decode_response(
            HttpError(AppError::quota_exceeded("QUOTA_1D", "daily quota exceeded")).into_response(),
        )
        .await;
        assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(ra, None);
        assert_eq!(body["error"]["type"], "insufficient_quota");

        let (st, ra, body) = decode_response(
            HttpError(AppError::rate_limited("RL_HIT", "slow down", Some(45))).into_response(),
        )
        .await;
        assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(ra.as_deref(), Some("45"));
        assert_eq!(body["error"]["code"], "RL_HIT");

        // 2. Non-client Api errors MUST sanitize raw details (and handle multibyte UTF-8 safely)
        let multibyte_raw = format!("敏感代理地址10.99.88.77:1080 {}", "中".repeat(300));
        let (st, ra, body) = decode_response(
            HttpError(AppError::service_unavailable(
                ErrorPhase::Routing,
                "NO_ACCOUNT",
                multibyte_raw.clone(),
                Some(12),
            ))
            .into_response(),
        )
        .await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(ra.as_deref(), Some("12"));
        assert_eq!(body["error"]["message"], "Service temporarily unavailable");
        assert!(!body.to_string().contains("10.99.88.77"));

        let (st, ra, body) = decode_response(
            HttpError(AppError::service_unavailable(
                ErrorPhase::Upstream,
                "UPSTREAM_BUSY",
                "raw upstream proxy secret",
                Some(30),
            ))
            .into_response(),
        )
        .await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(ra.as_deref(), Some("30"));
        assert_eq!(
            body["error"]["message"],
            "Upstream capacity is temporarily busy, please retry shortly"
        );

        let (st, _, body) = decode_response(
            HttpError(AppError::service_unavailable(
                ErrorPhase::Internal,
                "INTERNAL_503",
                "secret internal detail",
                None,
            ))
            .into_response(),
        )
        .await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["error"]["message"], "Internal gateway error");

        let (st, _, body) = decode_response(
            HttpError(AppError::bad_gateway("UPSTREAM_502", multibyte_raw)).into_response(),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_GATEWAY);
        assert_eq!(body["error"]["message"], "Upstream service error");

        let (st, ra, body) = decode_response(
            HttpError(AppError::gateway_timeout("UPSTREAM_504", "raw timeout stack")).into_response(),
        )
        .await;
        assert_eq!(st, StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(ra.as_deref(), Some("5"));
        assert_eq!(body["error"]["message"], "Upstream request timed out");

        // 3. R2-220: Upstream 4xx categories preserve sanitized message (or fallback if empty)
        let (st, _, body) = decode_response(
            HttpError(AppError::Api {
                status: 400,
                code: "context_length_exceeded".into(),
                error_type: "invalid_request_error".into(),
                message: "Your input exceeds the context window".into(),
                phase: ErrorPhase::Upstream,
                category: ErrorCategory::ContextLimit,
                retry_after: None,
            })
            .into_response(),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["message"], "Your input exceeds the context window");

        let (_, _, empty_ctx_body) = decode_response(
            HttpError(AppError::Api {
                status: 400,
                code: "context_length_exceeded".into(),
                error_type: "invalid_request_error".into(),
                message: "   ".into(),
                phase: ErrorPhase::Upstream,
                category: ErrorCategory::ContextLimit,
                retry_after: None,
            })
            .into_response(),
        )
        .await;
        assert_eq!(
            empty_ctx_body["error"]["message"],
            "Request exceeds model context limit"
        );

        // 4. Invalid status code falls back to 500
        let (st, _, _) = decode_response(
            HttpError(AppError::Api {
                status: 9999,
                code: "WEIRD".into(),
                error_type: "api_error".into(),
                message: "bad".into(),
                phase: ErrorPhase::Client,
                category: ErrorCategory::Other,
                retry_after: None,
            })
            .into_response(),
        )
        .await;
        assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR);

        // 5. Database / Redis / Internal variants NEVER leak underlying error strings
        let (st, _, body) = decode_response(
            HttpError(AppError::Database("postgres://secret:pw@10.0.0.1/db".into())).into_response(),
        )
        .await;
        assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body["error"]["code"], "DATABASE_ERROR");
        assert_eq!(body["error"]["message"], "Internal database error");
        assert!(!body.to_string().contains("secret:pw"));

        let (st, _, body) = decode_response(
            HttpError(AppError::Redis("redis://:secret_redis@127.0.0.1:6389".into())).into_response(),
        )
        .await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["error"]["code"], "REDIS_ERROR");
        assert_eq!(body["error"]["message"], "Cache service temporarily unavailable");
        assert!(!body.to_string().contains("secret_redis"));

        let (st, _, body) = decode_response(
            HttpError(AppError::Internal(anyhow::anyhow!("internal secret token xyz"))).into_response(),
        )
        .await;
        assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body["error"]["code"], "INTERNAL_ERROR");
        assert_eq!(body["error"]["message"], "Internal server error");
        assert!(!body.to_string().contains("secret token xyz"));
    }

    #[derive(Debug, Deserialize)]
    struct SamplePayload {
        count: i64,
    }

    #[derive(Debug, Deserialize)]
    struct SampleQuery {
        page: i64,
    }

    #[tokio::test]
    async fn app_json_query_and_path_extractors_return_sanitized_json_errors() {
        let app = Router::new()
            .route(
                "/json",
                post(|AppJson(p): AppJson<SamplePayload>| async move { Json(json!({ "count": p.count })) }),
            )
            .route(
                "/raw",
                post(|GatewayBytes(b): GatewayBytes| async move { Json(json!({ "len": b.len() })) }),
            )
            .route(
                "/query",
                get(|AppQuery(q): AppQuery<SampleQuery>| async move { Json(json!({ "page": q.page })) }),
            )
            .route(
                "/items/{id}",
                get(|AppPath(id): AppPath<i64>| async move { Json(json!({ "id": id })) }),
            )
            .layer(DefaultBodyLimit::max(64));

        // AppJson: valid
        let (st, _, body) = decode_response(
            app.clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/json")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(r#"{"count":7}"#))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body["count"], 7);

        // AppJson: missing Content-Type
        let (st, _, body) = decode_response(
            app.clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/json")
                        .body(Body::from(r#"{"count":7}"#))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "INVALID_CONTENT_TYPE");

        // AppJson: malformed JSON / wrong type (sanitized, no serde field leak)
        let (st, _, body) = decode_response(
            app.clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/json")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(r#"{"count":"oops"}"#))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "INVALID_JSON");
        assert!(!body["error"]["message"].as_str().unwrap().contains("count"));

        // AppJson: payload exceeds DefaultBodyLimit -> BytesRejection -> PAYLOAD_TOO_LARGE
        let big = format!(r#"{{"count":1,"pad":"{}"}}"#, "a".repeat(128));
        let (st, _, body) = decode_response(
            app.clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/json")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(big))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "PAYLOAD_TOO_LARGE");

        // GatewayBytes: valid & chunked/streamed oversized payload returns JSON 413 PAYLOAD_TOO_LARGE (never text/plain)
        let (st, _, body) = decode_response(
            app.clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/raw")
                        .body(Body::from("hello"))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body["len"], 5);

        let stream_chunks = futures_util::stream::iter(vec![
            Ok::<Bytes, std::io::Error>(Bytes::from(vec![b'x'; 40])),
            Ok::<Bytes, std::io::Error>(Bytes::from(vec![b'y'; 40])),
        ]);
        let resp_big_raw = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/raw")
                    .body(Body::from_stream(stream_chunks))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(
            resp_big_raw
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|ct| ct.contains("application/json")),
            "GatewayBytes 413 must return JSON envelope, not text/plain"
        );
        let (st, _, body) = decode_response(resp_big_raw).await;
        assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(body["error"]["code"], "PAYLOAD_TOO_LARGE");

        // AppQuery: valid & invalid
        let (st, _, body) = decode_response(
            app.clone()
                .oneshot(Request::builder().uri("/query?page=3").body(Body::empty()).unwrap())
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body["page"], 3);

        let (st, _, body) = decode_response(
            app.clone()
                .oneshot(Request::builder().uri("/query?page=abc").body(Body::empty()).unwrap())
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "INVALID_QUERY_PARAMS");

        // AppPath: valid & invalid
        let (st, _, body) = decode_response(
            app.clone()
                .oneshot(Request::builder().uri("/items/99").body(Body::empty()).unwrap())
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body["id"], 99);

        let (st, _, body) = decode_response(
            app.clone()
                .oneshot(Request::builder().uri("/items/not-a-number").body(Body::empty()).unwrap())
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "INVALID_PATH_PARAMS");
    }
}
