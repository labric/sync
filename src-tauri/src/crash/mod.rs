mod capture;
#[cfg(windows)]
mod symbols;

use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use chrono::{SecondsFormat, Utc};
use reqwest::{blocking::Client, header, redirect, StatusCode, Url};
use serde_json::json;
use uuid::Uuid;

const SEND_PENDING: &str = "--send-pending-panics";
// Each helper bounds its network work and trims the queue to the most recent panics.
const SEND_BUDGET: Duration = Duration::from_secs(5);
const MAX_PENDING: usize = 32;
// Capture sends bounded names. An oversized local file is never uploaded.
const MAX_REPORT_BYTES: u64 = 32 * 1024;

struct Settings {
    endpoint: Url,
    key: header::HeaderValue,
    directory: PathBuf,
}

#[cfg(not(feature = "crash-smoke-test"))]
fn settings() -> Option<Settings> {
    let project = option_env!("GOOGLE_ERROR_REPORTING_PROJECT")?;
    let key = option_env!("GOOGLE_ERROR_REPORTING_API_KEY")?;
    if project.is_empty() || key.is_empty() {
        return None;
    }
    let mut endpoint = Url::parse("https://clouderrorreporting.googleapis.com").ok()?;
    endpoint
        .path_segments_mut()
        .ok()?
        .extend(["v1beta1", "projects", project, "events:report"]);
    let mut key = header::HeaderValue::from_str(key).ok()?;
    key.set_sensitive(true);
    let directory = dirs::data_local_dir()?
        .join("co.labric.sync")
        .join("crashes");
    Some(Settings {
        endpoint,
        key,
        directory,
    })
}

#[cfg(feature = "crash-smoke-test")]
fn settings() -> Option<Settings> {
    use std::net::IpAddr;

    let endpoint = Url::parse(&std::env::var("LABRIC_SYNC_CRASH_TEST_URL").ok()?).ok()?;
    let directory = PathBuf::from(std::env::var_os("LABRIC_SYNC_CRASH_TEST_DIR")?);
    let host = endpoint
        .host_str()?
        .trim_matches(['[', ']'])
        .parse::<IpAddr>()
        .ok()?;
    if endpoint.scheme() != "http"
        || !host.is_loopback()
        || !endpoint.username().is_empty()
        || endpoint.password().is_some()
        || !directory.is_absolute()
    {
        return None;
    }
    let key = header::HeaderValue::from_static("smoke-test");
    Some(Settings {
        endpoint,
        key,
        directory,
    })
}

/// Returns true for a helper invocation or a clean exit from the smoke test.
pub(super) fn start() -> bool {
    let arg = std::env::args_os().nth(1);
    if arg.as_deref() == Some(SEND_PENDING.as_ref()) {
        if let Some(settings) = settings() {
            let _ = send(&settings);
        }
        return true;
    }

    if let Some(settings) = settings() {
        capture::install(save);
        if pending(&settings.directory).is_ok_and(|files| !files.is_empty()) {
            start_sender();
        }
        #[cfg(feature = "crash-smoke-test")]
        {
            if arg.as_deref() == Some("--crash-smoke-drain".as_ref()) {
                return true;
            }
            capture::smoke_test();
        }
    }
    false
}

fn start_sender() {
    let Ok(executable) = std::env::current_exe() else {
        return;
    };
    if let Ok(mut child) = Command::new(executable)
        .arg(SEND_PENDING)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        // Reap the child if the app stays open after the panic.
        let _ = thread::Builder::new().spawn(move || child.wait());
    }
}

fn save(frames: Vec<String>, location: Option<String>) {
    if let Some(settings) = settings() {
        if spool(&settings.directory, &frames, location.as_deref()).is_ok() {
            start_sender();
        }
    }
}

fn spool(directory: &Path, frames: &[String], location: Option<&str>) -> io::Result<()> {
    use std::fmt::Write;

    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(directory)?;
    check_directory(directory)?;

    let now = Utc::now();
    let mut message = format!(
        "LabricSyncPanic: {}/{}",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    if let Some(sha) = option_env!("SYNC_BUILD_SHA") {
        let _ = write!(message, " (build {sha})");
    }
    if let Some(location) = location {
        let _ = write!(message, " at {location}");
    }
    if !frames.is_empty() {
        message.push_str("\nstack backtrace:");
        for (index, name) in frames.iter().enumerate() {
            let _ = write!(message, "\n{index:>4}: {name}");
        }
    }
    let report = json!({
        "eventTime": now.to_rfc3339_opts(SecondsFormat::Millis, true),
        "serviceContext": {"service": "labric-sync", "version": env!("CARGO_PKG_VERSION")},
        "message": message,
        "context": {"reportLocation": {"functionName": concat!(module_path!(), "::save")}}
    });

    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer(file.as_file_mut(), &report)?;
    file.as_file().sync_all()?;
    let name = format!("{}.json", Uuid::now_v7());
    file.persist(directory.join(name))?;
    #[cfg(unix)]
    fs::File::open(directory)?.sync_all()?;
    Ok(())
}

fn check_directory(directory: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(directory)?;
    if !metadata.is_dir() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(())
}

fn pending(directory: &Path) -> io::Result<Vec<PathBuf>> {
    let mut files: Vec<_> = fs::read_dir(directory)?
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let report = name
                .to_str()
                .and_then(|name| name.strip_suffix(".json"))
                .and_then(|stem| Uuid::parse_str(stem).ok())
                .is_some_and(|id| id.get_version_num() == 7);
            report && entry.file_type().is_ok_and(|kind| kind.is_file())
        })
        .map(|entry| entry.path())
        .collect();
    files.sort_unstable();
    Ok(files)
}

fn send(settings: &Settings) -> Result<(), Box<dyn std::error::Error>> {
    check_directory(&settings.directory)?;
    let lock = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(settings.directory.join("upload.lock"))?;
    // A later helper waits for the earlier one, then sees reports saved mid-upload.
    lock.lock()?;
    let mut files = pending(&settings.directory)?;
    if files.is_empty() {
        return Ok(());
    }
    let old = files.len().saturating_sub(MAX_PENDING);
    for path in files.drain(..old) {
        fs::remove_file(path)?;
    }

    let builder = Client::builder().redirect(redirect::Policy::none());
    #[cfg(feature = "crash-smoke-test")]
    let builder = builder.no_proxy();
    let client = builder.build()?;
    let deadline = Instant::now() + SEND_BUDGET;
    for path in files {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let mut body = Vec::new();
        fs::File::open(&path)?
            .take(MAX_REPORT_BYTES + 1)
            .read_to_end(&mut body)?;
        if body.is_empty() || body.len() as u64 > MAX_REPORT_BYTES {
            fs::remove_file(path)?;
            continue;
        }
        let response = client
            .post(settings.endpoint.clone())
            .header("x-goog-api-key", settings.key.clone())
            .header(header::CONTENT_TYPE, "application/json")
            .body(body)
            .timeout(remaining)
            .send()?;
        if response.status().is_server_error()
            || matches!(
                response.status(),
                StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
            )
        {
            break;
        }
        fs::remove_file(path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_published_panic_files_enter_the_queue() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("crashes");
        spool(
            &directory,
            &["labric_sync::start".to_owned()],
            Some("main.rs:10"),
        )
        .unwrap();
        fs::write(directory.join("diagnostic.json"), b"unrelated data").unwrap();
        fs::write(
            directory.join(format!("{}.json", Uuid::new_v4())),
            b"unrelated data",
        )
        .unwrap();

        let files = pending(&directory).unwrap();
        let [path] = files.as_slice() else {
            panic!("expected one queued panic");
        };
        let body: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        let message = body["message"].as_str().unwrap();
        assert!(message.contains("at main.rs:10"));
        assert!(message.contains("\n   0: labric_sync::start"));
    }
}
