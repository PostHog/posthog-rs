use std::fmt::{Display, Formatter};

use crate::emails::EmailError;

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Email(error) => error.source(),
            _ => None,
        }
    }
}

impl Display for Error {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Connection(msg) => write!(f, "Connection Error: {msg}"),
            Error::Serialization(msg) => write!(f, "Serialization Error: {msg}"),
            Error::AlreadyInitialized => write!(f, "Client already initialized"),
            Error::NotInitialized => write!(f, "Client not initialized"),
            Error::PanicHookAlreadyInstalled => write!(f, "Panic hook already installed"),
            Error::InvalidTimestamp(msg) => write!(f, "Invalid Timestamp: {msg}"),
            Error::InvalidArgument(msg) => write!(f, "Invalid Argument: {msg}"),
            Error::InconclusiveMatch(msg) => write!(f, "Inconclusive Match: {msg}"),
            Error::RateLimit => write!(f, "Rate limited"),
            Error::BadRequest(msg) => write!(f, "Bad Request: {msg}"),
            Error::ServerError { status, message } => {
                write!(f, "Server Error (HTTP {status}): {message}")
            }
            Error::Unauthorized => write!(f, "Unauthorized: invalid or missing API token"),
            Error::BillingLimitExceeded(msg) => {
                write!(f, "Billing Limit Exceeded: {msg}")
            }
            Error::Email(error) => write!(f, "Email Error: {error}"),
        }
    }
}

/// Errors that can occur when using the PostHog client.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// Network or HTTP error when communicating with PostHog API
    Connection(String),
    /// Error serializing or deserializing JSON data
    Serialization(String),
    /// Global client was already initialized via `init_global`
    AlreadyInitialized,
    /// Global client was not initialized before use
    NotInitialized,
    /// Panic autocapture hook was already installed
    PanicHookAlreadyInstalled,
    /// Timestamp could not be parsed or is invalid
    InvalidTimestamp(String),
    /// An argument was invalid, such as a blank ID
    InvalidArgument(String),
    /// Flag evaluation was inconclusive (e.g., missing required properties, unknown operator)
    InconclusiveMatch(String),
    /// HTTP 429 — the server is rate limiting requests
    RateLimit,
    /// HTTP 400 or 413 — the request was malformed or too large
    BadRequest(String),
    /// HTTP 5xx — the server encountered an error
    ServerError {
        /// HTTP status code returned by the server.
        status: u16,
        /// Response body or error message returned by the server.
        message: String,
    },
    /// HTTP 401 — invalid or missing Bearer token
    Unauthorized,
    /// HTTP 402 — billing quota exceeded (non-retryable)
    BillingLimitExceeded(String),
    /// A transactional email request failed; see [`EmailError`].
    Email(EmailError),
}

impl From<EmailError> for Error {
    fn from(error: EmailError) -> Self {
        Error::Email(error)
    }
}

/// Hyper's connector refuses a non-`http` URL with this message only when
/// reqwest was built without TLS.
const NOT_HTTP_CONNECT_ERROR: &str = "invalid URL, scheme is not http";

pub(crate) const MISSING_TLS_MESSAGE: &str = "this build has no TLS, so it can't send to an https host. Enable the posthog crate's `tls` or `tls-no-provider` Cargo feature.";

/// Whether `error` failed because reqwest was built without TLS. Such a
/// request can never succeed, so callers must not retry it.
pub(crate) fn is_missing_tls(error: &reqwest::Error) -> bool {
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        if cause.to_string() == NOT_HTTP_CONNECT_ERROR {
            return true;
        }
        source = cause.source();
    }
    false
}

/// Describe a failed request, naming the missing TLS feature when that is why.
pub(crate) fn request_error_message(error: &reqwest::Error) -> String {
    if is_missing_tls(error) {
        MISSING_TLS_MESSAGE.to_string()
    } else {
        error.to_string()
    }
}

/// The error an https request fails with in a build without TLS. Fails the
/// test when the error is not recognized, so a reworded connector error can't
/// silently turn the missing-TLS handling off. Assumes no other crate in the
/// test build turns on reqwest's TLS.
#[cfg(all(test, not(any(feature = "tls", feature = "tls-no-provider"))))]
pub(crate) fn missing_tls_error() -> reqwest::Error {
    let error = reqwest::blocking::Client::new()
        .get("https://127.0.0.1:1")
        .send()
        .unwrap_err();
    assert!(is_missing_tls(&error), "unrecognized error: {:?}", error);
    error
}

impl Error {
    /// Construct an error from an HTTP response's status and body.
    /// Returns `None` for success (2xx) status codes.
    pub(crate) fn from_http_response(status: u16, body: String) -> Option<Self> {
        match status {
            200..=299 => None,
            401 => Some(Error::Unauthorized),
            402 => Some(Error::BillingLimitExceeded(body)),
            429 => Some(Error::RateLimit),
            400 | 413 => Some(Error::BadRequest(body)),
            500..=599 => Some(Error::ServerError {
                status,
                message: body,
            }),
            _ => Some(Error::Connection(format!(
                "Unexpected HTTP status {status}: {body}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn success_returns_none() {
        assert!(Error::from_http_response(200, String::new()).is_none());
        assert!(Error::from_http_response(201, String::new()).is_none());
        assert!(Error::from_http_response(299, String::new()).is_none());
    }

    #[test]
    fn rate_limit() {
        let err = Error::from_http_response(429, String::new()).unwrap();
        assert!(matches!(err, Error::RateLimit));
    }

    #[test]
    fn bad_request_preserves_body() {
        let err = Error::from_http_response(400, "invalid payload".to_string()).unwrap();
        match err {
            Error::BadRequest(msg) => assert_eq!(msg, "invalid payload"),
            _ => panic!("expected BadRequest"),
        }
    }

    #[test]
    fn payload_too_large() {
        let err = Error::from_http_response(413, "too large".to_string()).unwrap();
        match err {
            Error::BadRequest(msg) => assert_eq!(msg, "too large"),
            _ => panic!("expected BadRequest for 413"),
        }
    }

    #[test]
    fn server_error_preserves_status_and_body() {
        let err = Error::from_http_response(503, "unavailable".to_string()).unwrap();
        match err {
            Error::ServerError { status, message } => {
                assert_eq!(status, 503);
                assert_eq!(message, "unavailable");
            }
            _ => panic!("expected ServerError"),
        }
    }

    #[test]
    fn unexpected_status_becomes_connection_error() {
        let err = Error::from_http_response(302, "redirect".to_string()).unwrap();
        match err {
            Error::Connection(msg) => {
                assert!(msg.contains("302"));
                assert!(msg.contains("redirect"));
            }
            _ => panic!("expected Connection"),
        }
    }
}
