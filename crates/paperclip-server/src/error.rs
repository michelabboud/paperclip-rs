//! `ApiError`: the one error type routes return.
//!
//! Wire shape is always `{"error": "..."}`. Internal failures (including
//! every store `Database` error) answer a generic 500 and log the detail
//! server-side; raw SQL and driver messages never reach the client.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("not found: {0}")]
    NotFound(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("{0}")]
    IssuePaused(Box<paperclip_db::tree_control::TreePauseGate>),
    #[error("unauthorized")]
    Unauthorized(String),
    #[error("forbidden: {0}")]
    Forbidden(String),
    #[error("validation failed: {0}")]
    Validation(String),
    /// Client shape/semantic bad request (400); body is the
    /// upstream message verbatim where pinned (Phase 36 E36-7).
    #[error("bad request: {0}")]
    BadRequest(String),
    /// Server-side detail is kept for logs only; the body is generic.
    #[error("internal error: {0}")]
    Internal(String),
    /// Rate-limited (Phase 10 S8.2 webhook `none` fire cap).
    #[error("too many requests: {0}")]
    TooManyRequests(String),
}

impl ApiError {
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::NotFound(message.into())
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::Conflict(message.into())
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::Unauthorized(message.into())
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::Forbidden(message.into())
    }

    pub fn validation(message: impl Into<String>) -> Self {
        Self::Validation(message.into())
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::BadRequest(message.into())
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::Internal(message.into())
    }

    pub fn too_many_requests(message: impl Into<String>) -> Self {
        Self::TooManyRequests(message.into())
    }

    pub fn status(&self) -> StatusCode {
        match self {
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::Conflict(_) | Self::IssuePaused(_) => StatusCode::CONFLICT,
            Self::Unauthorized(_) => StatusCode::UNAUTHORIZED,
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::Validation(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
            Self::TooManyRequests(_) => StatusCode::TOO_MANY_REQUESTS,
        }
    }
}

impl From<paperclip_db::StoreError> for ApiError {
    fn from(err: paperclip_db::StoreError) -> Self {
        match err {
            paperclip_db::StoreError::NotFound(msg) => Self::NotFound(msg),
            paperclip_db::StoreError::Conflict(msg) => Self::Conflict(msg),
            paperclip_db::StoreError::IssuePaused(gate) => Self::IssuePaused(gate),
            paperclip_db::StoreError::TreeControlInvalid(msg) => Self::Validation(msg),
            paperclip_db::StoreError::TreeControlForbidden => Self::Forbidden(err.to_string()),
            // Database, InvalidData and InvalidJson are operator-visible
            // defects, not client errors: generic 500, detail in logs.
            other => Self::Internal(other.to_string()),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = self.status();
        let message = match &self {
            Self::Internal(detail) => {
                tracing::error!(error = %detail, "internal api error");
                "internal server error".to_owned()
            }
            Self::IssuePaused(gate) => {
                return (
                    status,
                    Json(json!({
                        "error": gate.to_string(),
                        "code": paperclip_db::tree_control::ISSUE_PAUSED,
                        "details": {
                            "holdId": gate.hold_id,
                            "rootIssueId": gate.root_issue_id,
                            "issueId": gate.issue_id,
                            "mode": gate.mode,
                        },
                    })),
                )
                    .into_response();
            }
            Self::NotFound(msg)
            | Self::Conflict(msg)
            | Self::Unauthorized(msg)
            | Self::Forbidden(msg)
            | Self::TooManyRequests(msg)
            | Self::Validation(msg)
            | Self::BadRequest(msg) => msg.clone(),
        };
        (status, Json(json!({ "error": message }))).into_response()
    }
}

pub type ApiResult<T> = Result<T, ApiError>;
