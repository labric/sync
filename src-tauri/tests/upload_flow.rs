//! Runs the real upload loop against a local stand-in for the Labric server
//! and the storage it hands out upload URLs for, and checks where every file
//! ends up: uploaded, failed with a reason, or back on the queue.
//!
//! The stand-in answers the three requests the loop makes: `upload-urls`,
//! the PUT to the URL it returned, and `confirm-upload`.

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use parking_lot::Mutex;
use serde_json::{json, Value};
use tauri::test::{mock_builder, mock_context, noop_assets, MockRuntime};
use tauri::Manager;
use tauri_plugin_store::StoreExt;
use uuid::Uuid;

use labric_sync_lib::{
    create_shared_client, enqueue_scanned_files, process_upload_queue, FileUploadStatus,
    SessionContext, SessionContextState, UploadConfig, UploadConfigState, UploadOptions,
    UploadProgress, UploadProgressState, UploadQueue, UploadQueueGeneration, UploadStatusLog,
    WatchedFolderState, SETTINGS_STORE_FILENAME,
};

// ── The stand-in server ─────────────────────────────────────────────────

#[derive(Clone, Debug)]
struct Request {
    method: String,
    path: String,
    head: String,
    body: Vec<u8>,
}

impl Request {
    fn is_upload_urls(&self) -> bool {
        self.path == "/api/sync/upload-urls"
    }

    fn is_put(&self) -> bool {
        self.method == "PUT"
    }

    fn is_confirm(&self) -> bool {
        self.path.ends_with("/confirm-upload")
    }

    /// The names of the files a request for upload URLs asks about.
    fn file_names(&self) -> Vec<String> {
        let body: Value = serde_json::from_slice(&self.body).unwrap();
        body["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|file| file["fileName"].as_str().unwrap().to_string())
            .collect()
    }
}

struct Reply {
    delay: Duration,
    status: u16,
    body: String,
}

impl Reply {
    fn ok(body: Value) -> Self {
        Self::status(200, body.to_string())
    }

    fn status(status: u16, body: impl Into<String>) -> Self {
        Self {
            delay: Duration::ZERO,
            status,
            body: body.into(),
        }
    }

    fn after(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }
}

struct Server {
    url: String,
    requests: Arc<Mutex<Vec<Request>>>,
}

impl Server {
    fn start(handler: impl Fn(&Request, &str) -> Reply + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let handler = Arc::new(handler);
        {
            let (url, requests) = (url.clone(), requests.clone());
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let (url, requests, handler) = (url.clone(), requests.clone(), handler.clone());
                    std::thread::spawn(move || {
                        let Some(request) = read_request(&stream) else {
                            return;
                        };
                        requests.lock().push(request.clone());
                        let reply = handler(&request, &url);
                        std::thread::sleep(reply.delay);
                        let _ = write_reply(&stream, &reply);
                    });
                }
            });
        }
        Self { url, requests }
    }

    fn count(&self, matches: impl Fn(&Request) -> bool) -> usize {
        self.requests.lock().iter().filter(|r| matches(r)).count()
    }

    fn puts(&self) -> Vec<Request> {
        let requests = self.requests.lock();
        requests.iter().filter(|r| r.is_put()).cloned().collect()
    }
}

fn read_request(mut stream: &TcpStream) -> Option<Request> {
    let mut data = Vec::new();
    let mut buffer = vec![0u8; 64 * 1024];
    let head_end = loop {
        let read = stream.read(&mut buffer).ok()?;
        if read == 0 {
            return None;
        }
        data.extend_from_slice(&buffer[..read]);
        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break end;
        }
    };
    let head = String::from_utf8_lossy(&data[..head_end]).to_lowercase();
    let length: usize = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .map_or(0, |value| value.trim().parse().unwrap());
    while data.len() < head_end + 4 + length {
        let read = stream.read(&mut buffer).ok()?;
        if read == 0 {
            return None;
        }
        data.extend_from_slice(&buffer[..read]);
    }
    // The request line keeps its case: the path carries file names
    let request_line = String::from_utf8_lossy(&data[..head_end]);
    let mut parts = request_line.lines().next()?.split(' ');
    Some(Request {
        method: parts.next()?.to_string(),
        path: parts.next()?.to_string(),
        head,
        body: data[head_end + 4..head_end + 4 + length].to_vec(),
    })
}

fn write_reply(mut stream: &TcpStream, reply: &Reply) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
        reply.status,
        reply.body.len(),
        reply.body
    )
}

/// The server's usual answer to a request for upload URLs: every file needs
/// uploading, to a URL on this same server.
fn needs_upload(request: &Request, url: &str) -> Reply {
    upload_urls_reply(request, |name| needs_upload_result(name, url))
}

fn upload_urls_reply(request: &Request, result: impl Fn(&str) -> Option<Value>) -> Reply {
    let files: Vec<Value> = request
        .file_names()
        .iter()
        .filter_map(|name| result(name))
        .collect();
    Reply::ok(json!({ "success": true, "message": "ok", "files": files }))
}

fn needs_upload_result(name: &str, url: &str) -> Option<Value> {
    Some(json!({
        "file_name": name, "crc32c": null, "status": "needs_upload",
        "file_id": format!("id-{name}"), "upload_url": format!("{url}/put/{name}"),
    }))
}

fn confirmed() -> Reply {
    Reply::ok(json!({ "file_id": "x", "size_kilobytes": 1 }))
}

/// A server where everything works.
fn healthy(request: &Request, url: &str) -> Reply {
    if request.is_upload_urls() {
        needs_upload(request, url)
    } else if request.is_put() {
        Reply::status(200, "")
    } else {
        confirmed()
    }
}

// ── The app under test ──────────────────────────────────────────────────

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("labric-sync-upload-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        // The queue holds the path the watcher would report
        TempDir(fs::canonicalize(dir).unwrap())
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn write(&self, name: &str, content: &[u8]) -> String {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        path.to_string_lossy().to_string()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn token(exp: u64) -> String {
    let claims = json!({ "org_id": "org", "exp": exp });
    format!("header.{}.signature", URL_SAFE_NO_PAD.encode(claims.to_string()))
}

const FAR_FUTURE: u64 = 4_000_000_000;

fn fast_options() -> UploadOptions {
    UploadOptions {
        hash_cache_path: None,
        retry_delay: Duration::from_millis(50),
        upload_urls_timeout: Duration::from_secs(10),
        upload_base_timeout: Duration::from_secs(10),
        confirm_timeout: Duration::from_secs(10),
        confirm_retry_delay: Duration::from_millis(20),
        upload_url_max_age: Duration::from_secs(600),
    }
}

struct Harness {
    app: tauri::App<MockRuntime>,
    dir: TempDir,
    server: Server,
    queue: UploadQueue,
    config: UploadConfigState,
    progress: UploadProgressState,
    task: tokio::task::JoinHandle<()>,
}

impl Harness {
    /// Starts the upload loop with an empty queue, a valid token and no upload delay.
    fn start(server: Server) -> Self {
        Self::start_with(server, Some(token(FAR_FUTURE)), fast_options(), 5)
    }

    fn start_with(
        server: Server,
        token: Option<String>,
        options: UploadOptions,
        max_concurrent_uploads: usize,
    ) -> Self {
        let app = mock_builder()
            .plugin(tauri_plugin_store::Builder::default().build())
            .build(mock_context(noop_assets()))
            .expect("failed to build mock app");
        app.manage(UploadStatusLog::default());
        let dir = TempDir::new();
        let watched_folder: WatchedFolderState =
            Arc::new(Mutex::new(Some(dir.path().to_string_lossy().into_owned())));
        app.manage(watched_folder);
        let store = app.store(SETTINGS_STORE_FILENAME).unwrap();
        match token {
            Some(token) => store.set("token", token),
            None => {
                store.delete("token");
            }
        }

        let queue = UploadQueue::default();
        let config: UploadConfigState = Arc::new(Mutex::new(UploadConfig {
            server_url: server.url.clone(),
            upload_delay_ms: 0,
            max_concurrent_uploads,
            ..UploadConfig::default()
        }));
        let progress: UploadProgressState = Arc::new(Mutex::new(UploadProgress {
            total_queued: 0,
            total_uploaded: 0,
            total_failed: 0,
            in_flight: 0,
            current_uploading: None,
            last_error: None,
        }));
        let session: SessionContextState = Arc::new(Mutex::new(SessionContext::default()));

        let task = tokio::spawn(process_upload_queue(
            queue.clone(),
            UploadQueueGeneration::default(),
            config.clone(),
            progress.clone(),
            session,
            create_shared_client(),
            app.handle().clone(),
            options,
        ));
        Self {
            app,
            dir,
            server,
            queue,
            config,
            progress,
            task,
        }
    }

    /// Writes the files into the watched folder and queues them, as the
    /// initial scan would.
    fn add_files(&self, files: &[(&str, &[u8])]) {
        let paths = files
            .iter()
            .map(|(name, content)| self.dir.write(name, content))
            .collect();
        self.queue_paths(paths);
    }

    fn queue_paths(&self, paths: Vec<String>) {
        // Queued aside and moved over in one step, so the loop cannot take
        // the first files as a batch of their own before the rest arrive.
        let staged = UploadQueue::default();
        enqueue_scanned_files(
            paths,
            &self.dir.path().to_string_lossy(),
            &staged,
            &self.config,
            self.app.handle(),
            &|| false,
        );
        let mut staged = staged.lock();
        let mut queue = self.queue.lock();
        while let Some(item) = staged.pop_front() {
            queue.push_back(item);
        }
    }

    fn progress(&self) -> UploadProgress {
        self.progress.lock().clone()
    }

    /// The status of the file with this `/`-separated name. Windows records
    /// the path with its own separator.
    fn status(&self, name: &str) -> Option<FileUploadStatus> {
        let log = self.app.state::<UploadStatusLog>();
        let log = log.lock();
        log.iter()
            .find(|s| s.relative_path.replace('\\', "/") == name)
            .cloned()
    }

    fn stored_token(&self) -> Option<Value> {
        self.app.store(SETTINGS_STORE_FILENAME).unwrap().get("token")
    }

    /// Waits until nothing is queued or in flight and the given number of
    /// files have ended up uploaded or failed.
    async fn settled(&self, finished: usize) -> UploadProgress {
        let done = |p: &UploadProgress| {
            p.total_uploaded + p.total_failed == finished && p.in_flight == 0
        };
        self.wait_for(&format!("{finished} files to finish"), || {
            done(&self.progress()) && self.queue.lock().is_empty()
        })
        .await;
        self.progress()
    }

    async fn wait_for(&self, what: &str, condition: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !condition() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}; progress: {}, queue: {:?}, requests: {:?}",
                serde_json::to_string(&self.progress()).unwrap(),
                self.queue.lock().iter().map(|i| &i.relative_path).collect::<Vec<_>>(),
                self.server
                    .requests
                    .lock()
                    .iter()
                    .map(|r| format!("{} {}", r.method, r.path))
                    .collect::<Vec<_>>(),
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Lets the loop run for a while, for checking that something does not happen.
    async fn run_for(&self, duration: Duration) {
        tokio::time::sleep(duration).await;
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.task.abort();
        // The mock apps share one settings file; leave no token for the next test
        if let Ok(store) = self.app.store(SETTINGS_STORE_FILENAME) {
            store.delete("token");
        }
    }
}

// The mock apps of every test in this file share one settings file, and with
// it the token, so the tests run one at a time.
static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// ── A healthy server ────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn new_files_are_uploaded_whole_and_confirmed() {
    let _guard = ONE_AT_A_TIME.lock().await;
    let sync = Harness::start(Server::start(healthy));
    // Bigger than the pieces a file is hashed and sent in
    let large: Vec<u8> = (0..5_000_000u32).map(|i| (i % 251) as u8).collect();
    sync.add_files(&[
        ("check.txt", &b"123456789"[..]),
        ("run1/data.csv", &b"a,b\n1,2\n"[..]),
        ("large.bin", &large[..]),
    ]);

    let progress = sync.settled(3).await;

    assert_eq!(progress.total_uploaded, 3);
    assert_eq!(progress.total_failed, 0);
    assert_eq!(progress.total_queued, 0);
    assert_eq!(progress.last_error, None);
    for name in ["check.txt", "run1/data.csv", "large.bin"] {
        assert_eq!(sync.status(name).unwrap().status, "uploaded", "{name}");
        assert_eq!(sync.server.count(|r| r.path == format!("/put/{name}")), 1, "{name}");
        assert_eq!(
            sync.server.count(|r| r.path == format!("/api/sync/id-{name}/confirm-upload")),
            1,
            "{name}"
        );
    }
    let puts = sync.server.puts();
    let stored = puts.iter().find(|r| r.path == "/put/large.bin").unwrap();
    assert!(stored.body == large, "the stored bytes differ from the file");
    assert!(stored.head.contains("content-length: 5000000"), "{}", stored.head);
    assert!(!stored.head.contains("transfer-encoding"), "{}", stored.head);

    // What the server was told about the files, and with which token
    let requests = sync.server.requests.lock();
    let asked = requests.iter().find(|r| r.is_upload_urls()).unwrap();
    assert!(asked.head.contains("authorization: bearer header."), "{}", asked.head);
    let body: Value = serde_json::from_slice(&asked.body).unwrap();
    let check = body["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|file| file["fileName"] == "check.txt")
        .unwrap();
    assert_eq!(check["crc32c"], "4waSgw==", "the standard CRC32C check value");
    assert_eq!(check["contentType"], "text/plain");
    assert!(check["fileModifiedAt"].is_string());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_the_server_already_has_is_not_sent_again() {
    let _guard = ONE_AT_A_TIME.lock().await;
    let sync = Harness::start(Server::start(|request, url| {
        if !request.is_upload_urls() {
            return healthy(request, url);
        }
        upload_urls_reply(request, |name| {
            if name == "old.csv" {
                Some(json!({ "file_name": name, "crc32c": "x", "status": "exists",
                             "file_id": "id-old", "upload_url": null }))
            } else {
                needs_upload_result(name, url)
            }
        })
    }));
    sync.add_files(&[("old.csv", &b"old"[..]), ("new.csv", &b"new"[..])]);

    let progress = sync.settled(2).await;

    assert_eq!(progress.total_uploaded, 2);
    assert_eq!(sync.server.count(|r| r.path == "/put/old.csv"), 0);
    assert_eq!(sync.server.count(|r| r.path == "/put/new.csv"), 1);
    assert_eq!(sync.status("old.csv").unwrap().status, "uploaded");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_hash_cache_is_written_for_the_next_launch() {
    let _guard = ONE_AT_A_TIME.lock().await;
    let cache_dir = TempDir::new();
    let cache_path = cache_dir.path().join("hash_cache.json");
    let options = UploadOptions {
        hash_cache_path: Some(cache_path.clone()),
        ..fast_options()
    };
    let sync = Harness::start_with(Server::start(healthy), Some(token(FAR_FUTURE)), options, 5);
    sync.add_files(&[("check.txt", &b"123456789"[..])]);
    sync.settled(1).await;

    sync.wait_for("the hash cache to be saved", || cache_path.exists())
        .await;

    let cache: Value = serde_json::from_slice(&fs::read(&cache_path).unwrap()).unwrap();
    let path = sync.dir.path().join("check.txt").to_string_lossy().to_string();
    assert_eq!(cache[&path]["crc32c"], "4waSgw==", "{cache}");
    assert_eq!(cache[&path]["size"], 9);
}

// ── Files that cannot be uploaded ───────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn a_file_the_server_rejects_fails_with_the_servers_reason() {
    let _guard = ONE_AT_A_TIME.lock().await;
    let sync = Harness::start(Server::start(|request, url| {
        if !request.is_upload_urls() {
            return healthy(request, url);
        }
        upload_urls_reply(request, |name| {
            if name == "long.csv" {
                Some(json!({ "file_name": name, "crc32c": "x", "status": "rejected",
                             "file_id": "", "upload_url": null,
                             "error": "The file path is too long" }))
            } else {
                needs_upload_result(name, url)
            }
        })
    }));
    sync.add_files(&[("long.csv", &b"x"[..]), ("fine.csv", &b"y"[..])]);

    let progress = sync.settled(2).await;

    assert_eq!((progress.total_uploaded, progress.total_failed), (1, 1));
    let status = sync.status("long.csv").unwrap();
    assert_eq!(status.status, "failed");
    assert_eq!(status.error.as_deref(), Some("The file path is too long"));
    assert_eq!(sync.server.count(|r| r.path == "/put/long.csv"), 0);
    assert_eq!(sync.status("fine.csv").unwrap().status, "uploaded");
}

// This used to leave the file counted as in flight for ever.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_the_server_leaves_out_of_its_answer_is_asked_about_again() {
    let _guard = ONE_AT_A_TIME.lock().await;
    let asked = Arc::new(AtomicUsize::new(0));
    let sync = Harness::start(Server::start(move |request, url| {
        if !request.is_upload_urls() {
            return healthy(request, url);
        }
        let first = asked.fetch_add(1, Ordering::SeqCst) == 0;
        upload_urls_reply(request, |name| {
            if first && name == "b.csv" {
                None
            } else {
                needs_upload_result(name, url)
            }
        })
    }));
    sync.add_files(&[("a.csv", &b"a"[..]), ("b.csv", &b"b"[..])]);

    let progress = sync.settled(2).await;

    assert_eq!((progress.total_uploaded, progress.total_failed), (2, 0));
    assert_eq!(sync.server.count(|r| r.path == "/put/b.csv"), 1);
}

// One file the server cannot accept used to keep every file sent with it
// retrying for ever.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_makes_the_server_refuse_a_batch_fails_alone() {
    let _guard = ONE_AT_A_TIME.lock().await;
    let sync = Harness::start(Server::start(|request, url| {
        if request.is_upload_urls() && request.file_names().contains(&"bad.csv".to_string()) {
            return Reply::status(400, r#"{"detail": "Invalid timestamp format"}"#);
        }
        healthy(request, url)
    }));
    sync.add_files(&[
        ("a.csv", &b"a"[..]),
        ("b.csv", &b"b"[..]),
        ("bad.csv", &b"x"[..]),
        ("c.csv", &b"c"[..]),
        ("d.csv", &b"d"[..]),
    ]);

    let progress = sync.settled(5).await;

    assert_eq!((progress.total_uploaded, progress.total_failed), (4, 1));
    let status = sync.status("bad.csv").unwrap();
    assert_eq!(status.status, "failed");
    assert!(
        status.error.as_deref().unwrap().contains("Invalid timestamp format"),
        "{status:?}"
    );
    for name in ["a.csv", "b.csv", "c.csv", "d.csv"] {
        assert_eq!(sync.status(name).unwrap().status, "uploaded", "{name}");
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_cannot_be_read_fails_instead_of_vanishing() {
    use std::os::unix::fs::PermissionsExt;

    let _guard = ONE_AT_A_TIME.lock().await;
    let sync = Harness::start(Server::start(healthy));
    sync.add_files(&[("locked.csv", &b"x"[..]), ("fine.csv", &b"y"[..])]);
    let locked = sync.dir.path().join("locked.csv");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

    let progress = sync.settled(2).await;
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o644)).unwrap();

    assert_eq!((progress.total_uploaded, progress.total_failed), (1, 1));
    let status = sync.status("locked.csv").unwrap();
    assert_eq!(status.status, "failed");
    assert!(
        status.error.as_deref().unwrap().contains("Could not read the file"),
        "{status:?}"
    );
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn a_file_another_program_has_locked_waits_and_uploads_once_released() {
    use std::os::windows::fs::OpenOptionsExt;

    let _guard = ONE_AT_A_TIME.lock().await;
    let sync = Harness::start(Server::start(healthy));
    let path = sync.dir.write("locked.csv", b"x");
    let lock = fs::OpenOptions::new().read(true).share_mode(0).open(&path).unwrap();
    sync.queue_paths(vec![path]);

    sync.run_for(Duration::from_secs(1)).await;
    assert_eq!(sync.progress().total_failed, 0);
    assert_eq!(sync.status("locked.csv").unwrap().status, "queued");

    drop(lock);
    let progress = sync.settled(1).await;
    assert_eq!((progress.total_uploaded, progress.total_failed), (1, 0));
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn a_locked_file_stops_waiting_once_its_folder_is_no_longer_watched() {
    use std::os::windows::fs::OpenOptionsExt;

    let _guard = ONE_AT_A_TIME.lock().await;
    let sync = Harness::start(Server::start(healthy));
    let path = sync.dir.write("locked.csv", b"x");
    let lock = fs::OpenOptions::new().read(true).share_mode(0).open(&path).unwrap();
    sync.queue_paths(vec![path]);
    sync.run_for(Duration::from_millis(300)).await;
    assert_eq!(sync.queue.lock().len() + sync.progress().in_flight, 1);

    *sync.app.state::<WatchedFolderState>().lock() = None;
    sync.settled(0).await;
    drop(lock);
    sync.run_for(Duration::from_millis(300)).await;

    assert_eq!(sync.server.puts().len(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_deleted_before_its_turn_is_dropped_quietly() {
    let _guard = ONE_AT_A_TIME.lock().await;
    let sync = Harness::start_with(
        Server::start(healthy),
        // No token yet, so the files wait on the queue
        None,
        fast_options(),
        5,
    );
    sync.add_files(&[("gone.csv", &b"x"[..]), ("kept.csv", &b"y"[..])]);
    fs::remove_file(sync.dir.path().join("gone.csv")).unwrap();
    sync.app
        .store(SETTINGS_STORE_FILENAME)
        .unwrap()
        .set("token", token(FAR_FUTURE));

    let progress = sync.settled(1).await;

    assert_eq!((progress.total_uploaded, progress.total_failed), (1, 0));
    assert_eq!(progress.in_flight, 0);
    let asked: Vec<String> = sync
        .server
        .requests
        .lock()
        .iter()
        .filter(|r| r.is_upload_urls())
        .flat_map(|r| r.file_names())
        .collect();
    assert_eq!(asked, ["kept.csv"]);
}

// ── A server that is failing ────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn files_wait_while_the_server_is_down_and_upload_when_it_is_back() {
    let _guard = ONE_AT_A_TIME.lock().await;
    let down = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let sync = {
        let down = down.clone();
        Harness::start(Server::start(move |request, url| {
            if request.is_upload_urls() && down.load(Ordering::SeqCst) {
                return Reply::status(503, "Service Unavailable");
            }
            healthy(request, url)
        }))
    };
    sync.add_files(&[("a.csv", &b"a"[..]), ("b.csv", &b"b"[..])]);

    sync.wait_for("the failure to be reported", || {
        sync.progress().last_error.is_some() && sync.server.count(|r| r.is_upload_urls()) >= 3
    })
    .await;
    let waiting = sync.progress();
    assert!(waiting.last_error.as_deref().unwrap().contains("503"));
    assert_eq!((waiting.total_uploaded, waiting.total_failed), (0, 0));

    down.store(false, Ordering::SeqCst);
    let progress = sync.settled(2).await;

    assert_eq!((progress.total_uploaded, progress.total_failed), (2, 0));
    assert_eq!(progress.last_error, None);
}

// Without a time limit this request would hold up the whole queue for ever.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_never_answers_is_given_up_on_and_tried_again() {
    let _guard = ONE_AT_A_TIME.lock().await;
    let asked = Arc::new(AtomicUsize::new(0));
    let options = UploadOptions {
        upload_urls_timeout: Duration::from_millis(300),
        ..fast_options()
    };
    let server = Server::start(move |request, url| {
        if request.is_upload_urls() && asked.fetch_add(1, Ordering::SeqCst) == 0 {
            return needs_upload(request, url).after(Duration::from_secs(30));
        }
        healthy(request, url)
    });
    let sync = Harness::start_with(server, Some(token(FAR_FUTURE)), options, 5);
    let started = Instant::now();
    sync.add_files(&[("a.csv", &b"a"[..])]);

    let progress = sync.settled(1).await;

    assert_eq!((progress.total_uploaded, progress.total_failed), (1, 0));
    assert_eq!(sync.server.count(|r| r.is_upload_urls()), 2);
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_upload_that_stalls_is_given_up_on_and_sent_again() {
    let _guard = ONE_AT_A_TIME.lock().await;
    let puts = Arc::new(AtomicUsize::new(0));
    let options = UploadOptions {
        upload_base_timeout: Duration::from_millis(300),
        ..fast_options()
    };
    let server = Server::start(move |request, url| {
        if request.is_put() && puts.fetch_add(1, Ordering::SeqCst) == 0 {
            return Reply::status(200, "").after(Duration::from_secs(30));
        }
        healthy(request, url)
    });
    let sync = Harness::start_with(server, Some(token(FAR_FUTURE)), options, 5);
    sync.add_files(&[("a.csv", &b"a"[..])]);

    let progress = sync.settled(1).await;

    assert_eq!((progress.total_uploaded, progress.total_failed), (1, 0));
    assert_eq!(sync.server.count(|r| r.is_put()), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_upload_gets_a_fresh_url_and_is_sent_again() {
    let _guard = ONE_AT_A_TIME.lock().await;
    let puts = Arc::new(AtomicUsize::new(0));
    let sync = Harness::start(Server::start(move |request, url| {
        if request.is_put() && puts.fetch_add(1, Ordering::SeqCst) < 2 {
            return Reply::status(403, "<Error>ExpiredToken</Error>");
        }
        healthy(request, url)
    }));
    sync.add_files(&[("a.csv", &b"a"[..])]);

    let progress = sync.settled(1).await;

    assert_eq!((progress.total_uploaded, progress.total_failed), (1, 0));
    assert_eq!(sync.server.count(|r| r.is_put()), 3);
    assert_eq!(sync.server.count(|r| r.is_upload_urls()), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_keeps_failing_is_given_up_on_and_shown_as_failed() {
    let _guard = ONE_AT_A_TIME.lock().await;
    let sync = Harness::start(Server::start(|request, url| {
        if request.is_put() {
            return Reply::status(500, "storage is down");
        }
        healthy(request, url)
    }));
    sync.add_files(&[("a.csv", &b"a"[..])]);

    let progress = sync.settled(1).await;

    assert_eq!((progress.total_uploaded, progress.total_failed), (0, 1));
    assert_eq!(sync.server.count(|r| r.is_put()), 3, "three tries");
    let status = sync.status("a.csv").unwrap();
    assert_eq!(status.status, "failed");
    assert!(status.error.as_deref().unwrap().contains("storage is down"), "{status:?}");
}

// A file waiting too long for an upload slot must not be sent to a URL the
// server has let expire, and the wait must not count against it.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_waited_too_long_for_a_slot_asks_for_a_fresh_url() {
    let _guard = ONE_AT_A_TIME.lock().await;
    let puts = Arc::new(AtomicUsize::new(0));
    let options = UploadOptions {
        upload_url_max_age: Duration::from_millis(300),
        ..fast_options()
    };
    let server = Server::start(move |request, url| {
        if request.is_put() && puts.fetch_add(1, Ordering::SeqCst) == 0 {
            return Reply::status(200, "").after(Duration::from_millis(900));
        }
        healthy(request, url)
    });
    // One upload at a time, so the second file waits for the slow first one
    let sync = Harness::start_with(server, Some(token(FAR_FUTURE)), options, 1);
    sync.add_files(&[("a.csv", &b"a"[..]), ("b.csv", &b"b"[..])]);

    let progress = sync.settled(2).await;

    assert_eq!((progress.total_uploaded, progress.total_failed), (2, 0));
    assert_eq!(sync.server.count(|r| r.is_upload_urls()), 2);
    assert_eq!(sync.server.count(|r| r.is_put()), 2, "no file was sent to a stale URL");
}

// The upload URL is made for the hash of the file as it was read. A file that
// changes while it waits for a slot must be read and asked about again, not
// sent to that URL with different content.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_changes_while_waiting_for_a_slot_is_checked_again() {
    let _guard = ONE_AT_A_TIME.lock().await;
    let puts = Arc::new(AtomicUsize::new(0));
    let first_put_started = puts.clone();
    let server = Server::start(move |request, url| {
        if request.is_put() && puts.fetch_add(1, Ordering::SeqCst) == 0 {
            return Reply::status(200, "").after(Duration::from_millis(900));
        }
        healthy(request, url)
    });
    // One upload at a time, so the second file waits for the slow first one
    let sync = Harness::start_with(server, Some(token(FAR_FUTURE)), fast_options(), 1);
    sync.add_files(&[("a.csv", &b"a"[..]), ("b.csv", &b"before"[..])]);

    sync.wait_for("the first upload to start", || {
        first_put_started.load(Ordering::SeqCst) > 0
    })
    .await;
    sync.dir.write("b.csv", b"after the change");

    let progress = sync.settled(2).await;

    assert_eq!((progress.total_uploaded, progress.total_failed), (2, 0));
    let bodies: Vec<Vec<u8>> = sync.server.puts().into_iter().map(|r| r.body).collect();
    assert_eq!(bodies, vec![b"a".to_vec(), b"after the change".to_vec()]);
    assert_eq!(
        sync.server.count(|r| r.is_upload_urls()),
        2,
        "the changed file was asked about again"
    );
}

// ── Confirming an upload ────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn a_confirmation_that_fails_once_is_repeated_without_resending_the_file() {
    let _guard = ONE_AT_A_TIME.lock().await;
    let confirms = Arc::new(AtomicUsize::new(0));
    let sync = Harness::start(Server::start(move |request, url| {
        if request.is_confirm() && confirms.fetch_add(1, Ordering::SeqCst) == 0 {
            return Reply::status(500, "Failed to update file metadata");
        }
        healthy(request, url)
    }));
    sync.add_files(&[("a.csv", &b"a"[..])]);

    let progress = sync.settled(1).await;

    assert_eq!((progress.total_uploaded, progress.total_failed), (1, 0));
    assert_eq!(sync.server.count(|r| r.is_confirm()), 2);
    assert_eq!(sync.server.count(|r| r.is_put()), 1);
}

// The server only counts a file as uploaded once it is confirmed, so this
// used to show a green tick for a file the server did not have.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_is_never_confirmed_is_not_reported_as_uploaded() {
    let _guard = ONE_AT_A_TIME.lock().await;
    let sync = Harness::start(Server::start(|request, url| {
        if request.is_confirm() {
            return Reply::status(500, "Failed to update file metadata");
        }
        healthy(request, url)
    }));
    sync.add_files(&[("a.csv", &b"a"[..])]);

    let progress = sync.settled(1).await;

    assert_eq!((progress.total_uploaded, progress.total_failed), (0, 1));
    assert_eq!(sync.status("a.csv").unwrap().status, "failed");
    assert_eq!(sync.server.count(|r| r.is_put()), 3, "the file is sent again each try");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_confirmation_the_server_refuses_fails_the_file_at_once() {
    let _guard = ONE_AT_A_TIME.lock().await;
    let sync = Harness::start(Server::start(|request, url| {
        if request.is_confirm() {
            return Reply::status(400, r#"{"detail": "File is too large"}"#);
        }
        healthy(request, url)
    }));
    sync.add_files(&[("a.csv", &b"a"[..])]);

    let progress = sync.settled(1).await;

    assert_eq!((progress.total_uploaded, progress.total_failed), (0, 1));
    assert_eq!(sync.server.count(|r| r.is_put()), 1);
    assert_eq!(sync.server.count(|r| r.is_confirm()), 1);
    let status = sync.status("a.csv").unwrap();
    assert!(status.error.as_deref().unwrap().contains("File is too large"), "{status:?}");
}

// ── The device's token ──────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn a_rejected_token_signs_the_device_out_and_keeps_the_queue() {
    let _guard = ONE_AT_A_TIME.lock().await;
    let sync = Harness::start(Server::start(|_, _| {
        Reply::status(403, "Failed to authenticate request")
    }));
    sync.add_files(&[("a.csv", &b"a"[..]), ("b.csv", &b"b"[..])]);

    sync.wait_for("the token to be cleared", || sync.stored_token().is_none())
        .await;
    sync.wait_for("the files to go back on the queue", || {
        sync.queue.lock().len() == 2 && sync.progress().in_flight == 0
    })
    .await;
    let asked = sync.server.count(|r| r.is_upload_urls());
    sync.run_for(Duration::from_millis(600)).await;

    assert_eq!(sync.server.count(|r| r.is_upload_urls()), asked, "nothing is sent without a token");
    assert_eq!(sync.queue.lock().len(), 2);
    assert_eq!(sync.progress().total_failed, 0);
}

// The server would reject it, and nothing would then ask the user to pair again.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_sent_with_an_expired_token() {
    let _guard = ONE_AT_A_TIME.lock().await;
    let sync = Harness::start_with(Server::start(healthy), Some(token(1_000)), fast_options(), 5);
    sync.add_files(&[("a.csv", &b"a"[..])]);

    sync.run_for(Duration::from_millis(800)).await;

    assert!(sync.server.requests.lock().is_empty());
    assert_eq!(sync.queue.lock().len(), 1);
    assert_eq!(sync.progress().in_flight, 0);
}
