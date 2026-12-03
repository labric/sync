use std::env;
use std::fs;
use std::io;
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tiny_http::{Header, Method, Request, Response, Server};

const API_PATH: &str = "/v1beta1/projects/sync-smoke/events:report";
// Allow native dump processing on CI runners while bounding every wait.
const TIMEOUT: Duration = Duration::from_secs(25);
const POLL: Duration = Duration::from_millis(25);
const QUIET: Duration = Duration::from_secs(2);
const MAX_BODY: usize = 32 * 1024;
const PRIVATE_VALUE: &str = "labric-smoke-private";
const NATIVE: (&str, &str, &str) = (
    "--crash-smoke-native",
    "LabricSyncNativeCrash",
    "smoke_native",
);
const PANIC: (&str, &str, &str) = ("--crash-smoke-panic", "LabricSyncPanic", "smoke_panic");
const DRAIN: &str = "--crash-smoke-drain";
type TestResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn main() -> TestResult<()> {
    let mut args = env::args_os().skip(1);
    let executable = args
        .next()
        .map(PathBuf::from)
        .ok_or("missing installed executable")?;
    let version = args
        .next()
        .and_then(|arg| arg.into_string().ok())
        .ok_or("missing app version")?;
    if !executable.is_absolute() || !executable.is_file() || args.next().is_some() {
        return Err(
            "usage: packaged_crash <absolute path to installed executable> <app version>".into(),
        );
    }
    let temp = tempfile::tempdir()?;
    let queue = temp.path().join(PRIVATE_VALUE);

    // Let the OS pick a port, then drop the socket so connection attempts fail.
    let address = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?.local_addr()?;
    let launch = |flag: &str| {
        Command::new(&executable)
            .arg(flag)
            .env(
                "LABRIC_SYNC_CRASH_TEST_URL",
                format!("http://{address}{API_PATH}"),
            )
            .env("LABRIC_SYNC_CRASH_TEST_DIR", &queue)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(Process)
    };

    let mut expected = Vec::new();
    if TcpStream::connect_timeout(&address, POLL).is_ok() {
        return Err("crash endpoint was reachable before offline capture".into());
    }
    for (flag, kind, symbol) in [NATIVE, PANIC, NATIVE, PANIC] {
        wait_for_exit(launch(flag)?, flag)?;
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let paths = pending(&queue)?;
            let mut new = paths
                .into_iter()
                .filter(|path| !expected.iter().any(|(id, _)| id == path));
            if let Some(path) = new.next() {
                if new.next().is_some() {
                    return Err(format!("{flag} created multiple crash reports").into());
                }
                let body = fs::read(&path)?;
                validate(&body, &version, kind, symbol)?;
                expected.push((path, body));
                break;
            }
            if Instant::now() >= deadline {
                return Err(format!("{flag} exited without persisting its crash").into());
            }
            thread::sleep(POLL);
        }
    }
    wait_for_exit(launch(DRAIN)?, DRAIN)?;
    expected.sort_unstable();
    let files = pending(&queue)?
        .into_iter()
        .map(|path| Ok((path.clone(), fs::read(path)?)))
        .collect::<io::Result<Vec<_>>>()?;
    if files != expected {
        return Err("offline retry changed or removed queued reports".into());
    }

    let server = Server::http(address)?;
    // The next process still crashes. Its helper must drain the old queue alongside the new report.
    let mut delivered = receive(
        launch(PANIC.0)?,
        PANIC.0,
        &server,
        &queue,
        expected.len() + 1,
    )?;
    for (_, body) in expected {
        let mut matches = delivered
            .iter()
            .enumerate()
            .filter_map(|(index, report)| (*report == body).then_some(index));
        let entry = matches
            .next()
            .ok_or("an offline crash was not delivered verbatim")?;
        if matches.next().is_some() {
            return Err("an offline crash was delivered more than once".into());
        }
        delivered.swap_remove(entry);
    }
    validate(&delivered[0], &version, PANIC.1, PANIC.2)?;
    receive(launch(DRAIN)?, DRAIN, &server, &queue, 0)?;
    println!("Installed app delivered four offline crashes and a fifth after reconnecting. A healthy restart sent no duplicates.");
    Ok(())
}

fn pending(queue: &Path) -> io::Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(queue) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "json")
        {
            paths.push(path);
        }
    }
    paths.sort_unstable();
    Ok(paths)
}

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for_exit(mut process: Process, flag: &str) -> TestResult<()> {
    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline {
        if let Some(status) = process.0.try_wait()? {
            return check_exit(status, flag);
        }
        thread::sleep(POLL);
    }
    Err(format!("{flag} did not exit").into())
}

fn check_exit(status: ExitStatus, flag: &str) -> TestResult<()> {
    if status.success() != (flag == DRAIN) {
        return Err(format!("unexpected status for {flag}: {status}").into());
    }
    Ok(())
}

fn receive(
    mut process: Process,
    flag: &str,
    server: &Server,
    queue: &Path,
    count: usize,
) -> TestResult<Vec<Vec<u8>>> {
    let deadline = Instant::now() + TIMEOUT;
    let mut delivered = Vec::new();
    let mut quiet_since = None;
    while Instant::now() < deadline {
        if let Some(request) = server.recv_timeout(POLL)? {
            // Acknowledge every request. Duplicate attempts must be visible to the test.
            delivered.push(report(request)?);
            if delivered.len() > count {
                return Err(format!("expected {count} reports, accepted an extra request").into());
            }
        }
        if let Some(status) = process.0.try_wait()? {
            check_exit(status, flag)?;
            if delivered.len() == count
                && pending(queue)?.is_empty()
                && quiet_since.get_or_insert_with(Instant::now).elapsed() >= QUIET
            {
                return Ok(delivered);
            }
        }
    }
    Err(format!(
        "queue retry accepted {} of {count} reports or did not empty the queue",
        delivered.len()
    )
    .into())
}

fn report(mut request: Request) -> TestResult<Vec<u8>> {
    if request.method() != &Method::Post || request.url() != API_PATH {
        return Err("wrong Google Error Reporting HTTP method or path".into());
    }
    let header = |name| {
        request
            .headers()
            .iter()
            .find(|header| header.field.equiv(name))
            .map(|header| header.value.as_str())
    };
    if header("x-goog-api-key") != Some("smoke-test")
        || header("content-type") != Some("application/json")
        || header("authorization").is_some()
        || header("cookie").is_some()
    {
        return Err("expected only a smoke-test credential and a JSON content type".into());
    }
    let length = request
        .body_length()
        .filter(|length| *length <= MAX_BODY)
        .ok_or("missing or oversized report body")?;
    let mut body = vec![0; length];
    request.as_reader().read_exact(&mut body)?;
    let json = Header::from_bytes("Content-Type", "application/json")
        .map_err(|()| "invalid content type")?;
    request.respond(Response::from_string("{}").with_header(json))?;
    Ok(body)
}

fn validate(body: &[u8], version: &str, expected_kind: &str, symbol: &str) -> TestResult<()> {
    let report: Value = serde_json::from_slice(body)?;
    let keys = report.as_object().ok_or("report is not a JSON object")?;
    if keys.len() != 4
        || report["serviceContext"] != json!({"service": "labric-sync", "version": version})
        || report["context"]
            != json!({"reportLocation": {"functionName": "labric_sync::crash::save"}})
    {
        return Err(
            "unexpected Google Error Reporting JSON fields, version or report location".into(),
        );
    }
    if !report["eventTime"]
        .as_str()
        .is_some_and(|time| time.contains('T') && time.ends_with('Z'))
    {
        return Err("report is missing a UTC event time".into());
    }
    let message = report["message"]
        .as_str()
        .ok_or("report is missing its crash message")?;
    let mut lines = message.lines();
    let (kind, build) = lines
        .next()
        .and_then(|line| line.split_once(": "))
        .ok_or("missing crash header")?;
    if kind != expected_kind {
        return Err(format!("expected {expected_kind} crash report").into());
    }
    let platform = format!("{}/{} (build ", env::consts::OS, env::consts::ARCH);
    let build = build
        .strip_prefix(&platform)
        .and_then(|build| build.strip_suffix(')'))
        .ok_or("missing app platform and build")?;
    if build.is_empty()
        || !build
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
    {
        return Err("missing app build identifier".into());
    }
    if lines.next() != Some("stack backtrace:") || lines.clone().next().is_none() {
        return Err("report is missing its Rust stack trace".into());
    }
    let mut resolved = false;
    for (index, frame) in lines.enumerate() {
        // Paths and arbitrary panic contents must stay out of Google reports.
        let name = frame
            .trim_start()
            .strip_prefix(&format!("{index}: "))
            .ok_or("invalid stack frame")?;
        if name.is_empty() || name.contains(['/', '\\']) || name.contains(PRIVATE_VALUE) {
            return Err("report leaked a local path or private crash text".into());
        }
        resolved |= name.split("::").any(|segment| segment == symbol);
    }
    if !resolved {
        return Err(format!("{kind} missing installed symbol {symbol}").into());
    }
    Ok(())
}
