use std::collections::HashSet;
use std::env;
use std::net::{Ipv4Addr, TcpListener};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{json, Value};
use tiny_http::{Header, Method, Response, Server};

const API_PATH: &str = "/v1beta1/projects/sync-smoke/events:report";
const PANIC: &str = "--crash-smoke-panic";
const DRAIN: &str = "--crash-smoke-drain";
const PRIVATE_VALUE: &str = "labric-smoke-private";
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(25);
// Give the final startup's asynchronous sender time to contact the mock.
const NO_RESEND_TIMEOUT: Duration = Duration::from_secs(5);
// Keep enough sanitized frames to diagnose missing symbols without flooding the CI log.
const STACK_PREVIEW_CHARS: usize = 1024;

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut args = env::args_os().skip(1);
    let executable = PathBuf::from(args.next().ok_or("missing installed executable")?);
    let version = args
        .next()
        .and_then(|value| value.into_string().ok())
        .ok_or("missing app version")?;
    assert!(
        executable.is_absolute() && executable.is_file() && args.next().is_none(),
        "usage: packaged_crash <absolute path to installed executable> <app version>"
    );

    let temp = tempfile::tempdir()?;
    let queue = temp.path().join(PRIVATE_VALUE);
    let offline_socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let offline = offline_socket.local_addr()?;
    let server = Server::http((Ipv4Addr::LOCALHOST, 0))?;
    let online = server
        .server_addr()
        .to_ip()
        .ok_or("expected TCP loopback")?;
    // Keep earlier senders offline after relaunch so only the new process can deliver reports.
    drop(offline_socket);

    let launch = |flag, address| {
        Command::new(&executable)
            .arg(flag)
            .env("LABRIC_SYNC_CRASH_TEST_DIR", &queue)
            .env(
                "LABRIC_SYNC_CRASH_TEST_URL",
                format!("http://{address}{API_PATH}"),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
    };

    for address in [offline, offline, online] {
        assert!(
            !launch(PANIC, address)?.success(),
            "installed app did not panic at startup"
        );
    }

    let mut events = HashSet::new();
    for _ in 0..3 {
        let mut request = server
            .recv_timeout(DELIVERY_TIMEOUT)?
            .ok_or("timed out waiting for a crash report")?;
        assert_eq!(request.method(), &Method::Post);
        assert_eq!(request.url(), API_PATH);
        let header = |name| {
            request
                .headers()
                .iter()
                .find(|header| header.field.equiv(name))
                .map(|header| header.value.as_str())
        };
        assert!(
            header("x-goog-api-key") == Some("smoke-test")
                && header("authorization").is_none()
                && header("cookie").is_none(),
            "request included unexpected credentials"
        );
        assert_eq!(header("content-type"), Some("application/json"));

        let report: Value = serde_json::from_reader(request.as_reader())?;
        assert_eq!(report.as_object().map(|fields| fields.len()), Some(4));
        assert!(
            report["serviceContext"] == json!({"service": "labric-sync", "version": version}),
            "report did not identify the installed release"
        );
        assert!(
            report["context"]
                == json!({"reportLocation": {"functionName": "labric_sync::crash::save"}}),
            "report did not identify the reporting function"
        );
        let time = report["eventTime"]
            .as_str()
            .ok_or("crash report is missing eventTime")?;
        assert!(
            time.contains('T') && time.ends_with('Z'),
            "expected UTC eventTime"
        );
        assert!(
            events.insert(time.to_owned()),
            "crash report was delivered more than once"
        );

        let message = report["message"]
            .as_str()
            .ok_or("crash report is missing message")?;
        assert!(
            message.starts_with("LabricSyncPanic:"),
            "expected a Rust panic report"
        );
        let (_, stack) = message
            .split_once("\nstack backtrace:\n")
            .ok_or("crash report is missing its Rust stack")?;
        assert!(
            !message.contains(PRIVATE_VALUE) && !stack.contains(['/', '\\']),
            "report exposed private crash text or a local file path"
        );
        assert!(
            stack
                .lines()
                .any(|frame| frame.split_once(": ").is_some_and(|(_, symbol)| {
                    let symbol = symbol.strip_suffix("()").unwrap_or(symbol);
                    symbol.rsplit("::").next() == Some("smoke_panic")
                })),
            "expected the installed smoke_panic symbol in this stack preview {:?}",
            stack.chars().take(STACK_PREVIEW_CHARS).collect::<String>()
        );

        // Acknowledge each request individually so a duplicate remains observable.
        let json =
            Header::from_bytes("Content-Type", "application/json").expect("valid HTTP header");
        request.respond(Response::from_string("{}").with_header(json))?;
    }

    assert!(
        launch(DRAIN, online)?.success(),
        "clean restart did not exit successfully"
    );
    assert!(
        server.recv_timeout(NO_RESEND_TIMEOUT)?.is_none(),
        "clean restart resent an acknowledged report"
    );
    println!("Installed app delivered three distinct startup panics and sent no duplicates after restart.");
    Ok(())
}
