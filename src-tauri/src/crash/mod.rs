mod capture;
mod queue;
mod send;
mod symbols;

use std::{path::PathBuf, sync::OnceLock};

use chrono::{SecondsFormat, Utc};
use reqwest::{header::HeaderValue, Url};
use serde_json::json;

use self::capture::CrashKind;

// Limit the stack sent to Google and the size of each queued report.
const MAX_FRAMES: usize = 32;
const SERVICE: &str = "labric-sync";

struct Settings {
    endpoint: Url,
    key: HeaderValue,
    directory: PathBuf,
}

fn settings() -> Option<&'static Settings> {
    static SETTINGS: OnceLock<Option<Settings>> = OnceLock::new();
    SETTINGS.get_or_init(load_settings).as_ref()
}

#[cfg(not(feature = "crash-smoke-test"))]
fn load_settings() -> Option<Settings> {
    let project = option_env!("GOOGLE_ERROR_REPORTING_PROJECT")?;
    let key = option_env!("GOOGLE_ERROR_REPORTING_API_KEY")?;
    if project.is_empty()
        || !project
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        || key.is_empty()
    {
        return None;
    }
    let endpoint = Url::parse(&format!(
        "https://clouderrorreporting.googleapis.com/v1beta1/projects/{project}/events:report"
    ))
    .ok()?;
    let directory = dirs::data_local_dir()?
        .join("co.labric.sync")
        .join("crashes");
    let mut key = HeaderValue::from_str(key).ok()?;
    key.set_sensitive(true);
    Some(Settings {
        endpoint,
        key,
        directory,
    })
}

#[cfg(feature = "crash-smoke-test")]
fn load_settings() -> Option<Settings> {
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
    Some(Settings {
        endpoint,
        key: HeaderValue::from_static("smoke-test"),
        directory,
    })
}

/// Returns true when this invocation is a crash helper or a packaged smoke test.
pub(super) fn start() -> bool {
    let mut uploader = None;
    if capture::run_monitor(save, || {
        uploader = settings().and_then(send::start);
    }) {
        if let Some(uploader) = uploader {
            uploader.finish();
        }
        return true;
    }

    if settings().is_some() {
        capture::install(save);
        #[cfg(feature = "crash-smoke-test")]
        {
            if std::env::args_os()
                .nth(1)
                .is_some_and(|arg| arg == "--crash-smoke-drain")
            {
                return true;
            }
            capture::smoke_test();
        }
    }
    false
}

fn save(kind: CrashKind, build_id: String, frames: Vec<u64>) {
    let Some(settings) = settings() else {
        return;
    };
    let frames = &frames[..frames.len().min(MAX_FRAMES)];
    let names = symbols::resolve(&build_id, frames);
    let body = report(kind, &build_id, frames, &names);
    let _ = queue::save(&settings.directory, &body);
}

fn report(kind: CrashKind, build_id: &str, frames: &[u64], names: &[Option<String>]) -> Vec<u8> {
    use std::fmt::Write;

    let kind = match kind {
        CrashKind::Panic => "LabricSyncPanic",
        CrashKind::Native => "LabricSyncNativeCrash",
    };
    let mut message = format!(
        "{kind}: {}/{} (build {build_id})",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    if !frames.is_empty() {
        message.push_str("\nstack backtrace:");
    }
    for (index, offset) in frames.iter().enumerate() {
        if let Some(name) = names.get(index).and_then(Option::as_deref) {
            let _ = write!(message, "\n{index:>4}: {name}");
        } else {
            let _ = write!(message, "\n{index:>4}: labric-sync+0x{offset:x}");
        }
    }

    json!({
        "eventTime": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        "serviceContext": {"service": SERVICE, "version": env!("CARGO_PKG_VERSION")},
        "message": message,
        "context": {"reportLocation": {"functionName": concat!(module_path!(), "::save")}}
    })
    .to_string()
    .into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_lists_resolved_names_and_unknown_offsets() {
        let body = report(
            CrashKind::Panic,
            "abcdef",
            &[0x123, 0x456],
            &[Some("labric_sync::start".to_owned()), None],
        );
        let report: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let message = report["message"].as_str().unwrap();
        assert!(message.starts_with("LabricSyncPanic:"));
        assert!(message.contains("build abcdef"));
        assert!(message.contains("\n   0: labric_sync::start"));
        assert!(message.contains("\n   1: labric-sync+0x456"));
        assert_eq!(
            report["context"]["reportLocation"]["functionName"],
            "labric_sync::crash::save"
        );
    }
}
