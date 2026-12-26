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
    #[error("Issue is paused by a subtree hold")]
    IssuePaused {
        gate: Box<paperclip_db::tree_control::TreePauseGate>,
        show_issue: bool,
        show_root: bool,
    },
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
    /// Request body exceeds the route limit (413).
    #[error("payload too large: {0}")]
    PayloadTooLarge(String),
    /// Request media type is not accepted (415).
    #[error("unsupported media type: {0}")]
    UnsupportedMediaType(String),
    /// Coded error with a details object (W3-20b health/refresh
    /// failures): body `{error, code, details}` (TS HttpError).
    #[error("{message}")]
    Detailed {
        status: StatusCode,
        message: String,
        code: String,
        details: serde_json::Value,
    },
}

impl ApiError {
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::NotFound(message.into())
    }

    pub fn resource_not_found() -> Self {
        Self::not_found("resource not found")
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

    pub fn payload_too_large(message: impl Into<String>) -> Self {
        Self::PayloadTooLarge(message.into())
    }

    pub fn unsupported_media_type(message: impl Into<String>) -> Self {
        Self::UnsupportedMediaType(message.into())
    }

    pub fn detailed(
        status: StatusCode,
        message: impl Into<String>,
        code: impl Into<String>,
        details: serde_json::Value,
    ) -> Self {
        Self::Detailed {
            status,
            message: message.into(),
            code: code.into(),
            details,
        }
    }

    pub(crate) async fn with_tree_access<T>(
        state: &crate::AppState,
        actor: &crate::auth::Actor,
        company_id: uuid::Uuid,
        result: paperclip_db::StoreResult<T>,
    ) -> ApiResult<T> {
        let Err(paperclip_db::StoreError::IssuePaused(gate)) = result else {
            return Ok(result?);
        };
        let ids = std::collections::BTreeSet::from([gate.issue_id, gate.root_issue_id]);
        let board = crate::routes_tree_control::tree_board_actor(actor);
        let readable = crate::routes_tree_control::filter_tree_references(
            state,
            company_id,
            board.as_ref(),
            Vec::new(),
            ids,
        )
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "could not verify access to blocking tree hold");
            Default::default()
        });
        Err(Self::IssuePaused {
            show_issue: readable.contains(&gate.issue_id),
            show_root: readable.contains(&gate.root_issue_id),
            gate,
        })
    }

    /// The name of what is wrong, where there is one.
    pub(crate) fn code(&self) -> Option<&str> {
        match self {
            Self::Detailed { code, .. } => Some(code),
            _ => None,
        }
    }

    /// What whoever asked is told. What only the operator may know is logged.
    pub(crate) fn told(&self) -> String {
        match self {
            Self::Internal(detail) => {
                tracing::error!(error = %detail, "internal api error");
                "internal server error".to_owned()
            }
            Self::NotFound(message)
            | Self::Conflict(message)
            | Self::Unauthorized(message)
            | Self::Forbidden(message)
            | Self::TooManyRequests(message)
            | Self::PayloadTooLarge(message)
            | Self::UnsupportedMediaType(message)
            | Self::Validation(message)
            | Self::BadRequest(message)
            | Self::Detailed { message, .. } => message.clone(),
            Self::IssuePaused { .. } => self.to_string(),
        }
    }

    pub fn status(&self) -> StatusCode {
        match self {
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::Conflict(_) | Self::IssuePaused { .. } => StatusCode::CONFLICT,
            Self::Unauthorized(_) => StatusCode::UNAUTHORIZED,
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::Detailed { status, .. } => *status,
            Self::Validation(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
            Self::TooManyRequests(_) => StatusCode::TOO_MANY_REQUESTS,
            Self::PayloadTooLarge(_) => StatusCode::PAYLOAD_TOO_LARGE,
            Self::UnsupportedMediaType(_) => StatusCode::UNSUPPORTED_MEDIA_TYPE,
        }
    }
}

impl From<paperclip_db::StoreError> for ApiError {
    fn from(err: paperclip_db::StoreError) -> Self {
        match err {
            paperclip_db::StoreError::NotFound(_) => Self::resource_not_found(),
            paperclip_db::StoreError::Conflict(msg) => Self::Conflict(msg),
            paperclip_db::StoreError::NotStartedByOthers
            | paperclip_db::StoreError::HasRun { .. }
            | paperclip_db::StoreError::HeldBack { .. } => Self::Conflict(err.to_string()),
            paperclip_db::StoreError::IssuePaused(gate) => Self::IssuePaused {
                gate,
                show_issue: false,
                show_root: false,
            },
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
        if let Self::Detailed {
            status,
            message,
            code,
            details,
        } = &self
        {
            return (
                *status,
                Json(json!({
                    "error": message,
                    "code": code,
                    "details": details,
                })),
            )
                .into_response();
        }
        let message = match &self {
            Self::IssuePaused {
                gate,
                show_issue,
                show_root,
            } => {
                let mut details = json!({ "mode": gate.mode });
                if *show_issue {
                    details["issueId"] = json!(gate.issue_id);
                }
                if *show_root {
                    details["rootIssueId"] = json!(gate.root_issue_id);
                    details["holdId"] = json!(gate.hold_id);
                }
                let message = match (*show_issue, *show_root) {
                    (true, true) => gate.to_string(),
                    (true, false) => format!("Issue {} is paused by a subtree hold", gate.issue_id),
                    _ => self.to_string(),
                };
                return (
                    status,
                    Json(json!({
                        "error": message,
                        "code": paperclip_db::tree_control::ISSUE_PAUSED,
                        "details": details,
                    })),
                )
                    .into_response();
            }
            other => other.told(),
        };
        (status, Json(json!({ "error": message }))).into_response()
    }
}

pub type ApiResult<T> = Result<T, ApiError>;
