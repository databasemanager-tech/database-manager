use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};

/// `code` is stable and translated by the web UI; internal details are only logged.
pub enum Error {
    Invalid(&'static str),
    Unauthorized,
    BadCredentials,
    Forbidden,
    /// The operator switched this tenant off.
    Suspended,
    NotFound,
    Conflict(&'static str),
    TooManyAttempts,
    /// The plan does not include this; the code says what.
    PlanLimit(&'static str),
    Internal(String),
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let (status, code) = match self {
            Error::Invalid(code) => (StatusCode::UNPROCESSABLE_ENTITY, code),
            Error::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized"),
            Error::BadCredentials => (StatusCode::UNAUTHORIZED, "bad_credentials"),
            Error::Forbidden => (StatusCode::FORBIDDEN, "forbidden"),
            Error::Suspended => (StatusCode::FORBIDDEN, "tenant_suspended"),
            Error::NotFound => (StatusCode::NOT_FOUND, "not_found"),
            Error::Conflict(code) => (StatusCode::CONFLICT, code),
            Error::TooManyAttempts => (StatusCode::TOO_MANY_REQUESTS, "too_many_attempts"),
            Error::PlanLimit(code) => (StatusCode::PAYMENT_REQUIRED, code),
            Error::Internal(detail) => {
                tracing::error!("{detail}");
                (StatusCode::INTERNAL_SERVER_ERROR, "internal")
            }
        };
        (status, Json(serde_json::json!({ "error": code }))).into_response()
    }
}

impl Error {
    /// For the server's own logs.
    pub fn detail(&self) -> &str {
        match self {
            Error::Invalid(code) | Error::Conflict(code) | Error::PlanLimit(code) => code,
            Error::Internal(detail) => detail,
            Error::NotFound => "not found",
            _ => "refused",
        }
    }
}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        if let sqlx::Error::Database(db) = &error {
            if db.is_foreign_key_violation() {
                return Error::Conflict("in_use");
            }
            if db.is_unique_violation() {
                return Error::Conflict("duplicate");
            }
        }
        Error::Internal(error.to_string())
    }
}
