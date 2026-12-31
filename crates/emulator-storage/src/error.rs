use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::json;

pub(crate) type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug)]
pub(crate) struct Error {
    status: StatusCode,
    pub(crate) message: String,
}

impl Error {
    pub(crate) fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    pub(crate) fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    pub(crate) fn not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, "Not Found.")
    }

    pub(crate) fn not_implemented(what: impl std::fmt::Display) -> Self {
        let message = format!("Not implemented in this emulator: {what}.");
        Self::new(StatusCode::NOT_IMPLEMENTED, message)
    }

    pub(crate) fn internal(source: impl std::fmt::Display) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, source.to_string())
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let Self { status, message } = self;
        tracing::debug!(%status, message, "returning Storage error response");
        let error = json!({ "error": { "code": status.as_u16(), "message": message } });
        (status, Json(error)).into_response()
    }
}
