//! One error type. `message` is safe to show; `detail` goes to the log only.

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};

#[derive(Debug)]
pub struct Fail {
    pub status: StatusCode,
    pub message: String,
    pub detail: String,
}

pub type Res<T> = Result<T, Fail>;

impl Fail {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self { status: StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), message: message.into(), detail: String::new() }
    }
    pub fn bad(message: impl Into<String>) -> Self {
        Self::new(400, message)
    }
    pub fn detail(mut self, detail: impl ToString) -> Self {
        self.detail = detail.to_string();
        self
    }
    pub fn log(&self) {
        if self.status.is_server_error() || !self.detail.is_empty() {
            tracing::warn!(status = self.status.as_u16(), detail = self.detail, "{}", self.message);
        }
    }
}

/// Why a request failed, all the way down. The address is left out, because some carry things that don't belong in a log.
pub fn cause(e: reqwest::Error) -> String {
    let e = e.without_url();
    let mut out = e.to_string();
    let mut next = std::error::Error::source(&e);
    while let Some(inner) = next {
        out += &format!(": {inner}");
        next = inner.source();
    }
    out
}

impl From<sqlx::Error> for Fail {
    fn from(e: sqlx::Error) -> Self {
        Self::new(500, "Something went wrong while saving or reading data.").detail(e)
    }
}

impl IntoResponse for Fail {
    fn into_response(self) -> Response {
        self.log();
        let title = if self.status.is_server_error() { "Something went wrong" } else { "That didn't work" };
        let body = crate::pages::message(title, &self.message);
        (self.status, body).into_response()
    }
}
