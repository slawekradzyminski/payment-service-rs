//! API errors with the Java service's bodies: `{"message": ...}` (`ErrorDto`), field-to-message
//! maps for validation, and Spring Boot's default error body for routing errors and failures.
//! Messages never echo request values, so card numbers cannot leak through errors or logs.

use std::collections::BTreeMap;

use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::json;

pub const BACKEND_UNAVAILABLE: &str = "Backend unavailable";
pub const MALFORMED_JSON: &str = "Malformed JSON request";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ApiError {
    /// `ErrorDto`.
    #[error("{status}: {message}")]
    Message { status: StatusCode, message: String },
    /// Bean-validation failures: field path to message, 400.
    #[error("validation failed")]
    Fields(BTreeMap<String, String>),
    /// Spring Boot's `{timestamp, status, error, path}` body (routing errors, 500).
    #[error("{0}")]
    Spring(StatusCode),
    /// 415 with the `Accept` header Spring answers.
    #[error("unsupported media type")]
    UnsupportedMediaType,
    /// 405 with the `Allow` header.
    #[error("method not allowed")]
    MethodNotAllowed(&'static str),
}

impl ApiError {
    #[must_use]
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self::Message {
            status,
            message: message.into(),
        }
    }

    #[must_use]
    pub fn status(&self) -> StatusCode {
        match self {
            Self::Message { status, .. } | Self::Spring(status) => *status,
            Self::Fields(_) => StatusCode::BAD_REQUEST,
            Self::UnsupportedMediaType => StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Self::MethodNotAllowed(_) => StatusCode::METHOD_NOT_ALLOWED,
        }
    }

    #[must_use]
    pub fn internal() -> Self {
        Self::Spring(StatusCode::INTERNAL_SERVER_ERROR)
    }
}

/// Marks a response whose Spring Boot error body still needs the request path; the outer
/// middleware ([`crate::http`]) renders it.
#[derive(Debug, Clone, Copy)]
pub struct SpringErrorMarker(pub StatusCode);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        match self {
            Self::Message { status, message } => {
                (status, Json(json!({ "message": message }))).into_response()
            }
            Self::Fields(fields) => (StatusCode::BAD_REQUEST, Json(fields)).into_response(),
            Self::Spring(status) => spring(status),
            Self::UnsupportedMediaType => {
                let mut response = spring(StatusCode::UNSUPPORTED_MEDIA_TYPE);
                response.headers_mut().insert(
                    header::ACCEPT,
                    HeaderValue::from_static(
                        "application/json, application/yaml, application/*+json",
                    ),
                );
                response
            }
            Self::MethodNotAllowed(allow) => {
                let mut response = spring(StatusCode::METHOD_NOT_ALLOWED);
                response
                    .headers_mut()
                    .insert(header::ALLOW, HeaderValue::from_static(allow));
                response
            }
        }
    }
}

fn spring(status: StatusCode) -> Response {
    let mut response = status.into_response();
    response.extensions_mut().insert(SpringErrorMarker(status));
    response
}

/// A failed backend internal-API call. `status`/`message` are what this service answers its own
/// caller; `backend_status` is the backend's HTTP status, or 0 when no response arrived.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct BackendError {
    pub status: StatusCode,
    pub message: String,
    pub backend_status: u16,
}

impl BackendError {
    #[must_use]
    pub fn unavailable(backend_status: u16) -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: BACKEND_UNAVAILABLE.to_owned(),
            backend_status,
        }
    }

    /// No response, a 5xx, or a 401, 403, 408 or 429: the same call may succeed later.
    #[must_use]
    pub fn is_transient(&self) -> bool {
        self.backend_status == 0
            || self.backend_status >= 500
            || matches!(self.backend_status, 401 | 403 | 408 | 429)
    }
}

impl From<BackendError> for ApiError {
    fn from(error: BackendError) -> Self {
        Self::new(error.status, error.message)
    }
}

/// A refused state transition is a conflict with the payment's current state.
impl From<crate::state_machine::TransitionError> for ApiError {
    fn from(error: crate::state_machine::TransitionError) -> Self {
        Self::new(StatusCode::CONFLICT, error.to_string())
    }
}

/// Database failures, classified as the Java exception handlers do.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// A constraint the database enforces (Spring's `DataIntegrityViolationException`).
    #[error("integrity violation: {0}")]
    Integrity(String),
    /// The row changed under a concurrent update (`ObjectOptimisticLockingFailureException`).
    #[error("optimistic lock failure")]
    OptimisticLock,
    /// Any other database or connection failure.
    #[error("database failure: {0}")]
    Infrastructure(String),
}

impl From<sqlx::Error> for StoreError {
    fn from(error: sqlx::Error) -> Self {
        if let sqlx::Error::Database(db) = &error
            && db.code().is_some_and(|code| code.starts_with("23"))
        {
            return Self::Integrity(db.message().to_owned());
        }
        Self::Infrastructure(error.to_string())
    }
}

impl From<StoreError> for ApiError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::Integrity(_) => {
                Self::new(StatusCode::CONFLICT, "Conflicting concurrent request")
            }
            StoreError::OptimisticLock => Self::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "Payment was updated concurrently, retry",
            ),
            StoreError::Infrastructure(message) => {
                tracing::error!(error = %message, "Request failed on the database");
                Self::internal()
            }
        }
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(error: sqlx::Error) -> Self {
        StoreError::from(error).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_backend_failures_are_the_documented_ones() {
        for status in [0, 500, 503, 401, 403, 408, 429] {
            assert!(BackendError::unavailable(status).is_transient(), "{status}");
        }
        for status in [400, 404, 409, 422] {
            let error = BackendError {
                status: StatusCode::BAD_REQUEST,
                message: String::new(),
                backend_status: status,
            };
            assert!(!error.is_transient(), "{status}");
        }
    }
}
