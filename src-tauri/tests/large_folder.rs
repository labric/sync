//! Watching a folder with very many files: queueing them, telling the window
//! about them, and watching them must all stay cheap as the folder grows.
//!
//! The tests that run by default use folders small enough to build quickly
//! and assert on things that do not depend on the machine's speed. The
//! `#[ignore]`d ones print timings for much larger folders:
//!
//!     cargo test --test large_folder -- --ignored --nocapture --test-threads=1
//!
//! Lives in an integration test target for the same reason as
//! watch_supersede.rs: on Windows the test binary needs the Common Controls
//! v6 manifest that build.rs injects via `rustc-link-arg-tests`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tauri::test::{mock_builder, mock_context, noop_assets, MockRuntime};
use tauri::{Listener, Manager};
use uuid::Uuid;

use labric_sync_lib::{
    enqueue_scanned_files, scan_folder_contents, send_activity_now, start_watching_impl,
    start_watching_off_the_async_runtime, FileChangeEvent, FileChangeLog, FileUploadStatus,
    UploadConfig, UploadConfigState, UploadQueue, UploadStatusLog, WatchGeneration,
    WatchStartOutcome, WatchedFolderState, WatcherState, ACTIVITY_SEND_INTERVAL,
    FILE_CHANGES_EVENT, FILE_UPLOAD_STATUSES_EVENT, MAX_FILE_CHANGE_LOG, MAX_UPLOAD_STATUS_LOG,
};

fn mock_app() -> tauri::App<MockRuntime> {
    mock_builder()
        .plugin(tauri_plugin_store::Builder::default().build())
        .manage(FileChangeLog::default())
        .manage(UploadStatusLog::default())
        .build(mock_context(noop_assets()))
        .expect("failed to build mock app")
}

/// Temp directory that cleans up on drop, without adding a tempfile dep
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("labric-sync-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn path_str(&self) -> String {
        self.0.to_string_lossy().to_string()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A folder of `files` one-byte files, a thousand to a subfolder.
fn folder_with(files: usize) -> TempDir {
    let dir = TempDir::new();
    for i in 0..files {
        let sub = dir.path().join(format!("d{:03}", i / 1000));
        if i % 1000 == 0 {
            fs::create_dir_all(&sub).unwrap();
        }
        fs::write(sub.join(format!("f{i:06}.txt")), b"x").unwrap();
    }
    dir
}

fn default_config() -> UploadConfigState {
    Arc::new(Mutex::new(UploadConfig::default()))
}

fn start(
    app: &tauri::App<MockRuntime>,
    dir: &TempDir,
    queue: &UploadQueue,
    watcher: &WatcherState,
) -> Result<WatchStartOutcome, String> {
    let generation: WatchGeneration = Arc::new(AtomicU64::new(1));
    start_watching_impl(
        dir.path_str(),
        app.handle(),
        watcher,
        queue,
        &default_config(),
        &Arc::new(Mutex::new(None)),
        &generation,
        1,
    )
}

/// Everything sent to the window, as the frontend would receive it.
#[derive(Default)]
struct Received {
    /// One entry per `file_changes` event: the changes it carried
    change_batches: Mutex<Vec<Vec<FileChangeEvent>>>,
    /// One entry per `file_upload_statuses` event
    status_batches: Mutex<Vec<Vec<FileUploadStatus>>>,
    /// Events under the names that used to carry one file each
    single_events: AtomicUsize,
}

fn receive(app: &tauri::App<MockRuntime>) -> Arc<Received> {
    let received = Arc::new(Received::default());
    {
        let received = received.clone();
        app.listen_any(FILE_CHANGES_EVENT, move |event| {
            let batch = serde_json::from_str(event.payload()).expect("a list of file changes");
            received.change_batches.lock().push(batch);
        });
    }
    {
        let received = received.clone();
        app.listen_any(FILE_UPLOAD_STATUSES_EVENT, move |event| {
            let batch = serde_json::from_str(event.payload()).expect("a list of statuses");
            received.status_batches.lock().push(batch);
        });
    }
    for single in ["file_change", "file_upload_status"] {
        let received = received.clone();
        app.listen_any(single, move |_| {
            received.single_events.fetch_add(1, Ordering::SeqCst);
        });
    }
    received
}

/// Waits out the send interval, then sends whatever is still held.
fn settle(app: &tauri::App<MockRuntime>) {
    std::thread::sleep(ACTIVITY_SEND_INTERVAL * 3);
    send_activity_now(app.handle());
}

// Each file used to be sent to the window twice, once as found and once as
// queued, and the window redrew its list for each.
#[test]
fn a_scan_is_sent_to_the_window_in_a_few_batches_rather_than_file_by_file() {
    const FILES: usize = 3000;
    let app = mock_app();
    let dir = folder_with(FILES);
    let received = receive(&app);
    let queue = UploadQueue::default();

    let started = Instant::now();
    let files = scan_folder_contents(&dir.path_str(), app.handle(), &|| false)
        .unwrap()
        .unwrap();
    enqueue_scanned_files(
        files,
        &dir.path_str(),
        &queue,
        &default_config(),
        app.handle(),
        &|| false,
    );
    let took = started.elapsed();
    settle(&app);

    assert_eq!(queue.lock().len(), FILES);
    assert_eq!(received.single_events.load(Ordering::SeqCst), 0);
    // No more than one send per interval while the work ran, and the last
    let most_sends = (took.as_millis() / ACTIVITY_SEND_INTERVAL.as_millis()) as usize + 2;
    let change_batches = received.change_batches.lock();
    let status_batches = received.status_batches.lock();
    assert!(
        (1..=most_sends).contains(&change_batches.len()),
        "{} file_changes events in {took:?}",
        change_batches.len()
    );
    assert!(
        (1..=most_sends).contains(&status_batches.len()),
        "{} file_upload_statuses events in {took:?}",
        status_batches.len()
    );
    // And never more in one send than the window keeps
    assert!(change_batches.iter().all(|batch| batch.len() <= MAX_FILE_CHANGE_LOG));
    assert!(status_batches.iter().all(|batch| batch.len() <= MAX_UPLOAD_STATUS_LOG));
}

/// Applies batches the way the frontend does: the latest change per path,
/// newest last, keeping the newest `MAX_FILE_CHANGE_LOG`.
fn changes_as_the_window_holds_them(batches: &[Vec<FileChangeEvent>]) -> Vec<FileChangeEvent> {
    let mut held: Vec<FileChangeEvent> = Vec::new();
    for batch in batches {
        for change in batch {
            held.retain(|c| c.path != change.path);
            held.push(change.clone());
        }
        let excess = held.len().saturating_sub(MAX_FILE_CHANGE_LOG);
        held.drain(..excess);
    }
    held
}

// Sending less must not change what the window ends up showing: the same
// files, in the same order, as the backlog it would load on opening.
#[test]
fn the_batches_leave_the_window_showing_what_the_backlog_holds() {
    const FILES: usize = 3000;
    let app = mock_app();
    let dir = folder_with(FILES);
    let received = receive(&app);
    let queue = UploadQueue::default();

    let files = scan_folder_contents(&dir.path_str(), app.handle(), &|| false)
        .unwrap()
        .unwrap();
    enqueue_scanned_files(
        files,
        &dir.path_str(),
        &queue,
        &default_config(),
        app.handle(),
        &|| false,
    );
    settle(&app);

    let shown: Vec<String> = changes_as_the_window_holds_them(&received.change_batches.lock())
        .into_iter()
        .map(|change| change.path)
        .collect();
    let backlog: Vec<String> = app
        .state::<FileChangeLog>()
        .lock()
        .iter()
        .map(|change| change.path.clone())
        .collect();
    assert_eq!(shown.len(), MAX_FILE_CHANGE_LOG);
    assert_eq!(shown, backlog);
    // Each file shown (the last ones scanned) has its status, here and there
    let statuses = app.state::<UploadStatusLog>();
    let statuses = statuses.lock();
    let mut sent_statuses = std::collections::HashMap::new();
    for status in received.status_batches.lock().iter().flatten() {
        sent_statuses.insert(status.relative_path.clone(), status.status.clone());
    }
    for path in shown.iter().filter(|path| path.ends_with(".txt")) {
        let relative = path.strip_prefix(&dir.path_str()).unwrap().trim_start_matches(['/', '\\']);
        assert_eq!(statuses.get(relative).map(|s| s.status.as_str()), Some("queued"), "{relative}");
        assert_eq!(sent_statuses.get(relative).map(String::as_str), Some("queued"), "{relative}");
    }
}

// A change to one file must still reach the window promptly, and on its own.
#[test]
fn a_single_change_still_reaches_the_window_within_a_moment() {
    let app = mock_app();
    let dir = TempDir::new();
    fs::write(dir.path().join("only.txt"), "x").unwrap();
    let received = receive(&app);

    scan_folder_contents(&dir.path_str(), app.handle(), &|| false)
        .unwrap()
        .unwrap();

    // Not sent by the test: the outbox must send by itself
    let deadline = Instant::now() + Duration::from_secs(5);
    while received.change_batches.lock().is_empty() {
        assert!(Instant::now() < deadline, "the change was never sent");
        std::thread::sleep(Duration::from_millis(10));
    }
    let batches = received.change_batches.lock();
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].len(), 1);
    assert!(batches[0][0].path.ends_with("only.txt"));
    assert_eq!(batches[0][0].event_type, "initial");
}

// Changes not yet sent when the folder is changed belong to the old folder;
// sent late, they would reappear in a list the window has just cleared.
#[test]
fn changes_from_a_folder_no_longer_watched_are_not_sent_after_the_next_one_starts() {
    let app = mock_app();
    let old = folder_with(50);
    let new = TempDir::new();
    fs::write(new.path().join("new.txt"), "x").unwrap();
    let received = receive(&app);

    // Noted but not yet sent...
    scan_folder_contents(&old.path_str(), app.handle(), &|| false)
        .unwrap()
        .unwrap();
    // ...when the user picks another folder
    let queue = UploadQueue::default();
    let watcher: WatcherState = Arc::new(Mutex::new(None));
    start(&app, &new, &queue, &watcher).unwrap();
    settle(&app);

    let old_folder = old.path_str();
    let stale: Vec<String> = received
        .change_batches
        .lock()
        .iter()
        .flatten()
        .filter(|change| change.path.starts_with(&old_folder))
        .map(|change| change.path.clone())
        .collect();
    assert!(stale.is_empty(), "{} stale changes, e.g. {:?}", stale.len(), stale.first());
}

fn open_descriptors() -> usize {
    fs::read_dir("/dev/fd").map(|entries| entries.count()).unwrap_or(0)
}

// The kqueue watcher held a descriptor open for every file it watched, so a
// folder with more files than the process may have open could not be watched.
#[cfg(target_os = "macos")]
#[test]
fn watching_does_not_hold_a_descriptor_open_per_file() {
    const FILES: usize = 2000;
    let app = mock_app();
    let dir = folder_with(FILES);
    let queue = UploadQueue::default();
    let watcher: WatcherState = Arc::new(Mutex::new(None));
    let before = open_descriptors();

    let outcome = start(&app, &dir, &queue, &watcher).expect("start failed");

    assert!(matches!(outcome, WatchStartOutcome::Started));
    let held = open_descriptors().saturating_sub(before);
    // Other tests in this binary open and close files of their own meanwhile
    assert!(held < FILES / 10, "{held} more descriptors open while watching {FILES} files");
}

// The `start_watching` command used to walk the folder on the async runtime,
// so nothing else on it ran until the walk was over.
#[tokio::test(flavor = "current_thread")]
async fn starting_a_watch_leaves_the_async_runtime_free() {
    let app = mock_app();
    let dir = folder_with(3000);
    // Runs whenever this (single) runtime thread is free to run it
    let turns = Arc::new(AtomicUsize::new(0));
    let other_work = {
        let turns = turns.clone();
        tokio::spawn(async move {
            loop {
                turns.fetch_add(1, Ordering::SeqCst);
                tokio::task::yield_now().await;
            }
        })
    };
    let queue = UploadQueue::default();
    let watcher: WatcherState = Arc::new(Mutex::new(None));
    let watched_folder: WatchedFolderState = Arc::new(Mutex::new(None));
    let generation: WatchGeneration = Arc::new(AtomicU64::new(0));

    // Other work has had no turn yet: nothing has awaited since it was spawned
    assert_eq!(turns.load(Ordering::SeqCst), 0);
    let outcome = start_watching_off_the_async_runtime(
        dir.path_str(),
        app.handle().clone(),
        watcher.clone(),
        queue.clone(),
        default_config(),
        watched_folder.clone(),
        generation.clone(),
    )
    .await
    .expect("start failed");
    let turns_during_start = turns.load(Ordering::SeqCst);
    other_work.abort();

    assert!(matches!(outcome, WatchStartOutcome::Started));
    assert_eq!(queue.lock().len(), 3000);
    assert_eq!(watched_folder.lock().as_deref(), Some(dir.path_str().as_str()));
    assert_eq!(generation.load(Ordering::SeqCst), 1);
    assert!(
        turns_during_start > 1,
        "other work on the runtime had {turns_during_start} turns while the watch started"
    );
}

// ── Timings for much larger folders (not run by default) ────────────────

fn files_from_env(default: usize) -> usize {
    std::env::var("LARGE_FOLDER_FILES")
        .ok()
        .and_then(|files| files.parse().ok())
        .unwrap_or(default)
}

#[test]
#[ignore = "timing for a large folder; see the top of this file"]
fn timing_queueing_scanned_files() {
    let app = mock_app();
    for files in [10_000, 20_000, 40_000, files_from_env(100_000)] {
        let dir = folder_with(files);
        let scanned = scan_folder_contents(&dir.path_str(), app.handle(), &|| false)
            .unwrap()
            .unwrap();
        let queue = UploadQueue::default();
        let started = Instant::now();
        enqueue_scanned_files(
            scanned,
            &dir.path_str(),
            &queue,
            &default_config(),
            app.handle(),
            &|| false,
        );
        println!("queueing {files} scanned files took {:?}", started.elapsed());
        assert_eq!(queue.lock().len(), files);
    }
}

#[test]
#[ignore = "timing for a large folder; see the top of this file"]
fn timing_starting_a_watch() {
    let files = files_from_env(100_000);
    let app = mock_app();
    let dir = folder_with(files);
    let received = receive(&app);
    let queue = UploadQueue::default();
    let watcher: WatcherState = Arc::new(Mutex::new(None));
    let before = open_descriptors();

    let started = Instant::now();
    let outcome = start(&app, &dir, &queue, &watcher);
    let took = started.elapsed();
    settle(&app);

    println!("starting a watch of {files} files: {outcome:?} in {took:?}");
    println!(
        "  descriptors open: {before} before, {} while watching",
        open_descriptors()
    );
    let change_batches = received.change_batches.lock();
    let status_batches = received.status_batches.lock();
    println!(
        "  sent to the window: {} file_changes events carrying {} changes, {} file_upload_statuses events carrying {} statuses",
        change_batches.len(),
        change_batches.iter().map(Vec::len).sum::<usize>(),
        status_batches.len(),
        status_batches.iter().map(Vec::len).sum::<usize>(),
    );
    assert!(matches!(outcome, Ok(WatchStartOutcome::Started)));
    assert_eq!(queue.lock().len(), files);

    // And the watch works: a change made now is picked up
    let late = dir.path().join("d000").join("late.txt");
    fs::write(&late, "x").unwrap();
    let late = late.to_string_lossy().to_string();
    let deadline = Instant::now() + Duration::from_secs(15);
    while !queue.lock().contains(&late) {
        assert!(Instant::now() < deadline, "a change after the start was not queued");
        std::thread::sleep(Duration::from_millis(20));
    }
    println!("  a file created afterwards was queued");
}
