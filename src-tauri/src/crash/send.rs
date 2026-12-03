use std::{
    fs, io,
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use super::{queue, Settings};
use reqwest::{blocking::Client, header, redirect, StatusCode};

// Check for newly persisted reports and for a previous helper releasing its lock.
const POLL_INTERVAL: Duration = Duration::from_secs(2);
// Keep each drain bounded, including the last attempt after the app exits.
const DRAIN_BUDGET: Duration = Duration::from_secs(5);
// Grow retry delays from one second to one minute for transient failures.
const FIRST_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(60);

pub(super) struct Uploader {
    shutdown: Sender<()>,
    thread: JoinHandle<()>,
}

impl Uploader {
    pub(super) fn finish(self) {
        drop(self.shutdown);
        let _ = self.thread.join();
    }
}

pub(super) fn start(settings: &'static Settings) -> Option<Uploader> {
    let (shutdown, monitor) = mpsc::channel();
    let thread = thread::Builder::new()
        .name("sync-crash-uploader".into())
        .spawn(move || run(settings, monitor))
        .ok()?;
    Some(Uploader { shutdown, thread })
}

fn run(settings: &Settings, monitor: Receiver<()>) {
    let builder = Client::builder().redirect(redirect::Policy::none());
    #[cfg(feature = "crash-smoke-test")]
    let builder = builder.no_proxy();
    let Ok(client) = builder.build() else {
        return;
    };
    let mut backoff = FIRST_BACKOFF;
    loop {
        let Ok(retry) = drain(&client, settings) else {
            return;
        };
        let delay = match retry {
            Some(retry_after) => {
                let delay = backoff.max(retry_after);
                backoff = (backoff * 2).min(MAX_BACKOFF);
                delay
            }
            None => {
                backoff = FIRST_BACKOFF;
                POLL_INTERVAL
            }
        };
        if monitor.recv_timeout(delay) == Err(RecvTimeoutError::Disconnected) {
            if retry.is_none() {
                // The monitor may have persisted another crash just before disconnect.
                let _ = drain(&client, settings);
            }
            return;
        }
    }
}

fn drain(client: &Client, settings: &Settings) -> io::Result<Option<Duration>> {
    let lock = queue::lock(&settings.directory, "upload.lock")?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Ok(None),
        Err(fs::TryLockError::Error(error)) => return Err(error),
    }
    let deadline = Instant::now() + DRAIN_BUDGET;
    for path in queue::pending(&settings.directory)? {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match queue::read(&path) {
            Ok(body) => {
                if let Some(delay) = upload(client, settings, body, remaining) {
                    return Ok(Some(delay));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {}
            Err(error) => return Err(error),
        }
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

fn upload(
    client: &Client,
    settings: &Settings,
    body: Vec<u8>,
    timeout: Duration,
) -> Option<Duration> {
    let response = client
        .post(settings.endpoint.clone())
        .header("x-goog-api-key", settings.key.clone())
        .header(header::CONTENT_TYPE, "application/json")
        .body(body)
        .timeout(timeout)
        .send();
    let Ok(response) = response else {
        return Some(Duration::ZERO);
    };

    let status = response.status();
    if status.is_server_error()
        || matches!(
            status,
            StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
        )
    {
        let delay = response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|header| header.to_str().ok())
            .and_then(retry_after)
            .unwrap_or_default();
        return Some(delay);
    }
    // Successful and permanent responses are terminal. Redirects are never followed.
    None
}

fn retry_after(value: &str) -> Option<Duration> {
    if let Ok(seconds) = value.parse() {
        return Some(Duration::from_secs(seconds));
    }
    let date = chrono::DateTime::parse_from_rfc2822(value).ok()?;
    Some(
        date.signed_duration_since(chrono::Utc::now())
            .to_std()
            .unwrap_or_default(),
    )
}
