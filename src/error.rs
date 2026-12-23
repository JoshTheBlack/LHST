//! One error type. `message` is safe to show; `detail` goes to the log only.

use axum::{
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};

/// What went wrong, for code that has to decide what to do next. The status alone can't tell, because several of these share one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Why {
    /// Something about the request, or a fault in this app.
    Ours,
    /// A service this app relies on failed or refused.
    Service,
    /// A service didn't answer, so it may or may not have done what it was asked.
    NoAnswer,
    /// Too many requests. Holds the seconds to wait.
    Busy(u64),
    /// Something an administrator has yet to set up.
    NotSetUp,
}

#[derive(Debug)]
pub struct Fail {
    pub status: StatusCode,
    pub message: String,
    pub detail: String,
    pub why: Why,
}

pub type Res<T> = Result<T, Fail>;

/// Proxies answer 502, 503 and 504 with a page of their own, taking them to mean this app is down, and the message is lost.
/// So the app never sends them, and trouble with another service is a 500.
impl Fail {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        let status = StatusCode::from_u16(status).ok().filter(|s| !matches!(s.as_u16(), 502..=504)).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        Self { status, message: message.into(), detail: String::new(), why: Why::Ours }
    }
    pub fn bad(message: impl Into<String>) -> Self {
        Self::new(400, message)
    }
    pub fn service(message: impl Into<String>) -> Self {
        Self { why: Why::Service, ..Self::new(500, message) }
    }
    pub fn no_answer(message: impl Into<String>) -> Self {
        Self { why: Why::NoAnswer, ..Self::new(500, message) }
    }
    pub fn busy(wait: u64, message: impl Into<String>) -> Self {
        Self { why: Why::Busy(wait), ..Self::new(429, message) }
    }
    pub fn not_set_up(message: impl Into<String>) -> Self {
        Self { why: Why::NotSetUp, ..Self::new(409, message) }
    }
    /// For a request that failed on its way or was refused. `who` is the service's name.
    pub fn from_call(who: &str, message: &str, e: reqwest::Error) -> Self {
        match e.status() {
            Some(StatusCode::TOO_MANY_REQUESTS) => Self::busy(WAIT, format!("{who} is busy. Please try again in a minute.")),
            _ => Self::service(message),
        }
        .detail(cause(e))
    }
    pub fn detail(mut self, detail: impl ToString) -> Self {
        self.detail = detail.to_string();
        self
    }
    /// Tells the caller when to come back, if the trouble is too many requests.
    fn headers(&self) -> HeaderMap {
        let wait = match self.why {
            Why::Busy(seconds) => Some((header::RETRY_AFTER, seconds.into())),
            _ => None,
        };
        wait.into_iter().collect()
    }
    pub fn into_reply(self, body: impl IntoResponse) -> Response {
        self.log();
        (self.status, self.headers(), body).into_response()
    }
    pub fn log(&self) {
        if self.status.is_server_error() || self.why != Why::Ours || !self.detail.is_empty() {
            tracing::warn!(status = self.status.as_u16(), detail = self.detail, "{}", self.message);
        }
    }
}

/// Seconds to wait when a busy service doesn't say.
const WAIT: u64 = 60;

/// How long a busy service asked to be left alone.
pub fn wait(headers: &HeaderMap) -> u64 {
    headers.get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok()).unwrap_or(WAIT).clamp(1, 3600)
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
        let title = if self.status.is_server_error() { "Something went wrong" } else { "That didn't work" };
        let body = crate::pages::message(title, &self.message);
        self.into_reply(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_never_look_like_the_app_being_down() {
        let sent = |f: Fail| {
            let r = f.into_response();
            (r.status().as_u16(), r.headers().get(header::RETRY_AFTER).map(|v| v.to_str().unwrap().to_string()))
        };
        for status in [502, 503, 504] {
            assert_eq!(sent(Fail::new(status, "x")), (500, None));
        }
        assert_eq!(sent(Fail::service("x")), (500, None));
        assert_eq!(sent(Fail::no_answer("x")), (500, None));
        assert_eq!(sent(Fail::busy(7, "x")), (429, Some("7".into())));
        assert_eq!(sent(Fail::not_set_up("x")), (409, None));
        assert_eq!(sent(Fail::bad("x")), (400, None));
    }
}
