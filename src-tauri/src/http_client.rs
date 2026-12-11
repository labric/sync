use reqwest::{Client, Response, StatusCode};
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Runtime};

use crate::sync_token::{is_token_rejection, sign_out_rejected_token};

/// Shared HTTP client for connection pooling across all modules.
pub type SharedHttpClient = Arc<Client>;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Finds a peer that went away without closing the connection, which would
/// otherwise leave a long upload waiting on it for ever.
const TCP_KEEPALIVE: Duration = Duration::from_secs(30);

/// Time limit for a small JSON request to the Labric server. Every request
/// sets a limit: one that never answers would stall the upload loop or the
/// heartbeat behind it.
pub const API_TIMEOUT: Duration = Duration::from_secs(30);

pub fn create_shared_client() -> SharedHttpClient {
    Arc::new(
        Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .tcp_keepalive(TCP_KEEPALIVE)
            .build()
            .expect("failed to build the HTTP client"),
    )
}

/// A request that did not succeed: the server's status, or none when no
/// response arrived.
#[derive(Debug, Clone)]
pub struct HttpFailure {
    pub status: Option<StatusCode>,
    pub message: String,
}

impl HttpFailure {
    pub fn transport(message: String) -> Self {
        Self {
            status: None,
            message,
        }
    }

    /// Whether the server refused the request for what it contains, so sending
    /// the same request again cannot succeed. Authentication failures, missing
    /// records, timeouts and rate limits can all clear up, so they do not count.
    pub fn is_refusal(&self) -> bool {
        self.status.is_some_and(|status| {
            status.is_client_error() && !matches!(status.as_u16(), 401 | 403 | 404 | 408 | 425 | 429)
        })
    }
}

/// Check an HTTP response status and return a descriptive error if it failed.
/// On success, returns the response unchanged for further processing.
pub async fn check_response(response: Response, context: &str) -> Result<Response, HttpFailure> {
    split_failure(response)
        .await
        .map_err(|(status, body)| failure(context, status, body))
}

/// `check_response` for a request sent with the device's Sync token. When the
/// server rejected that token, the device is signed out before the error returns.
pub async fn check_sync_failure<R: Runtime>(
    response: Response,
    context: &str,
    token: &str,
    app_handle: &AppHandle<R>,
) -> Result<Response, HttpFailure> {
    let (status, body) = match split_failure(response).await {
        Ok(response) => return Ok(response),
        Err(failure) => failure,
    };
    if is_token_rejection(status, &body) {
        sign_out_rejected_token(token, app_handle).await;
    }
    Err(failure(context, status, body))
}

/// `check_sync_failure` for callers that only report the error.
#[doc(hidden)]
pub async fn check_sync_response<R: Runtime>(
    response: Response,
    context: &str,
    token: &str,
    app_handle: &AppHandle<R>,
) -> Result<Response, String> {
    check_sync_failure(response, context, token, app_handle)
        .await
        .map_err(|failure| failure.message)
}

fn failure(context: &str, status: StatusCode, body: String) -> HttpFailure {
    HttpFailure {
        status: Some(status),
        message: format!("{context} failed with status {status}: {body}"),
    }
}

async fn split_failure(response: Response) -> Result<Response, (StatusCode, String)> {
    if response.status().is_success() {
        return Ok(response);
    }
    let status = response.status();
    let body = response
        .text()
        .await
        .unwrap_or_else(|_| "Unable to read response".to_string());
    Err((status, body))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failure_with(status: u16) -> HttpFailure {
        HttpFailure {
            status: Some(StatusCode::from_u16(status).unwrap()),
            message: String::new(),
        }
    }

    #[test]
    fn a_request_the_server_cannot_accept_is_a_refusal() {
        for status in [400, 413, 422] {
            assert!(failure_with(status).is_refusal(), "{status}");
        }
    }

    #[test]
    fn failures_that_can_clear_up_are_not_refusals() {
        for status in [401, 403, 404, 408, 429, 500, 502, 503] {
            assert!(!failure_with(status).is_refusal(), "{status}");
        }
        assert!(!HttpFailure::transport("connection reset".to_string()).is_refusal());
    }
}
