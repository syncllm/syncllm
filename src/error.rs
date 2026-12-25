use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::memory;

/// The error body of every REST response and failed MCP tool call.
#[derive(Debug, Clone, Serialize, Deserialize, thiserror::Error)]
#[error("{code}: {message}")]
pub struct ApiError {
    pub code: String,
    pub message: String,
    /// True when the same request can succeed later without a change.
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Box<Value>>,
}

pub type ApiResult<T> = std::result::Result<T, ApiError>;

impl ApiError {
    fn new(code: &str, message: impl Into<String>, retryable: bool) -> Self {
        ApiError {
            code: code.into(),
            message: message.into(),
            retryable,
            details: None,
        }
    }

    pub fn unauthenticated() -> Self {
        Self::new(
            "unauthenticated",
            "missing, unknown or revoked token",
            false,
        )
    }

    pub fn forbidden_operation(op: &str) -> Self {
        Self::new(
            "forbidden_operation",
            format!("this token does not allow {op}"),
            false,
        )
    }

    /// Restricted tokens get this for missing projects too, so they cannot
    /// probe which projects exist.
    pub fn forbidden_project() -> Self {
        Self::new(
            "forbidden_project",
            "this token does not allow the requested project or personal scope",
            false,
        )
    }

    pub fn unknown_project(name: &str) -> Self {
        Self::new(
            "unknown_project",
            format!("project {name:?} does not exist; `syncllm bind` creates a project"),
            false,
        )
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new("invalid_request", message, false)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new("not_found", message, false)
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new("conflict", message, false)
    }

    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new("unavailable", message, true)
    }

    pub fn status(&self) -> StatusCode {
        match self.code.as_str() {
            "unauthenticated" => StatusCode::UNAUTHORIZED,
            "forbidden_operation" | "forbidden_project" => StatusCode::FORBIDDEN,
            "unknown_project" | "not_found" => StatusCode::NOT_FOUND,
            "invalid_request" => StatusCode::BAD_REQUEST,
            "conflict" => StatusCode::CONFLICT,
            "unavailable" => StatusCode::SERVICE_UNAVAILABLE,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(err: sqlx::Error) -> Self {
        // Logged here and hidden from the client: messages can name internals.
        tracing::error!(error = %err, "database error");
        match err {
            sqlx::Error::Io(_)
            | sqlx::Error::Tls(_)
            | sqlx::Error::PoolTimedOut
            | sqlx::Error::PoolClosed
            | sqlx::Error::WorkerCrashed => Self::unavailable("the database is not reachable"),
            // query_canceled: statement_timeout ended the query.
            sqlx::Error::Database(e) if e.code().as_deref() == Some("57014") => {
                Self::unavailable("the database query took too long")
            }
            _ => Self::new("internal", "internal error", false),
        }
    }
}

impl From<memory::Error> for ApiError {
    fn from(err: memory::Error) -> Self {
        match err {
            memory::Error::Invalid(message) => Self::invalid(message),
            memory::Error::UnknownProject(name) => Self::unknown_project(&name),
            memory::Error::SupersedeTarget(_) => Self::conflict(err.to_string()),
            memory::Error::Embedding(message) => {
                tracing::error!(error = %message, "embedding error");
                Self::unavailable("the embedding model failed")
            }
            memory::Error::Db(err) => err.into(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status(), Json(self)).into_response()
    }
}
