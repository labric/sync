use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use sysinfo::{CpuRefreshKind, System};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, WebviewWindow};
use uuid::Uuid;

// File system constants
const DEVICE_ID_FILENAME: &str = "device_id.txt";

// Event type constants
pub const EVENT_TYPE_CREATED: &str = "created";
pub const EVENT_TYPE_MODIFIED: &str = "modified";
pub const EVENT_TYPE_DELETED: &str = "deleted";
pub const EVENT_TYPE_INITIAL: &str = "initial";
const EVENT_TYPE_OTHER: &str = "other";

// Memory conversion constant
const BYTES_TO_GB_DIVISOR: u64 = 1024 * 1024 * 1024;

mod http_client;
#[doc(hidden)]
pub use http_client::{check_sync_response, create_shared_client, SharedHttpClient};

fn show_main_window(window: &WebviewWindow) {
    let _ = window.unminimize();
    let _ = window.show();
    let _ = window.set_focus();
}

mod keyed_queue;
#[doc(hidden)]
pub use keyed_queue::KeyedQueue;

mod activity;
use activity::{clear_folder_activity, record_file_change};
// Public so integration tests can read what is sent to the window; not a real API
#[doc(hidden)]
pub use activity::{
    send_activity_now, FileChangeLog, UploadStatusLog, ACTIVITY_SEND_INTERVAL,
    FILE_CHANGES_EVENT, FILE_UPLOAD_STATUSES_EVENT, MAX_FILE_CHANGE_LOG, MAX_UPLOAD_STATUS_LOG,
    UPLOAD_PROGRESS_EVENT,
};

mod upload;
use tauri_plugin_store::StoreExt;
use upload::{
    add_to_upload_queue_sync, add_to_upload_queue_with_event_type, clear_session_context,
    clear_upload_queue, get_org_members, get_queue_size, get_session_context, get_upload_config,
    get_upload_progress, get_upload_status_backlog, restore_session_context,
    restore_upload_config, set_session_context, set_upload_config, trigger_manual_upload,
    HASH_CACHE_FILENAME,
};
// Public so integration tests can drive the watch lifecycle; not a real API
#[doc(hidden)]
pub use upload::{
    emit_file_upload_status, process_upload_queue, FileUploadStatus, SessionContext,
    SessionContextState, UploadConfig, UploadConfigState, UploadOptions, UploadProgress,
    UploadProgressState, UploadQueue, UploadQueueGeneration, SETTINGS_STORE_FILENAME,
};

mod heartbeat;
use heartbeat::{
    get_heartbeat_status, start_heartbeat, stop_heartbeat, update_heartbeat_config,
    HeartbeatStatus, HeartbeatStatusState, HeartbeatTaskState,
};
// Public so integration tests can check the token-rejection sign-out; not a real API
#[doc(hidden)]
pub use heartbeat::{HeartbeatConfig, HeartbeatState};

mod sync_token;
#[doc(hidden)]
pub use sync_token::{sign_out_rejected_token, store_rotated_token, TOKEN_REJECTED_STORE_KEY};

mod diagnostics;
use diagnostics::run_network_diagnostics;

#[doc(hidden)]
#[derive(Clone, Serialize, Deserialize)]
pub struct FileChangeEvent {
    pub path: String,
    pub event_type: String,
    pub timestamp: u64,
}

#[derive(Clone, Serialize, Deserialize)]
struct DeviceInfo {
    hostname: String,
    platform: String,
    release: String,
    arch: String,
    cpus: usize,
    total_memory: u64, // in GB
    os_type: String,
    device_id: String,
    device_fingerprint: String,
}

// Global watcher state
#[doc(hidden)]
pub type WatcherState = Arc<Mutex<Option<RecommendedWatcher>>>;
// Folder currently being watched, if any
#[doc(hidden)]
pub type WatchedFolderState = Arc<Mutex<Option<String>>>;

/// Tells the frontend the watched folder (or null) whenever it changes; the
/// heartbeat reports the same state as `is_watching`.
const WATCHED_FOLDER_CHANGED_EVENT: &str = "watched_folder_changed";

// Bumped by every start/stop request so an in-flight start (whose initial scan
// can take a long time on big folders) can detect it was superseded and abort
// instead of undoing a newer stop or folder change
#[doc(hidden)]
pub type WatchGeneration = Arc<AtomicU64>;

struct WatchGenerationState(WatchGeneration);

const WATCHED_FOLDER_STORE_KEY: &str = "watched_folder";

#[doc(hidden)]
#[derive(Debug)]
pub enum WatchStartOutcome {
    Started,
    Superseded,
}

#[tauri::command]
async fn start_watching(
    folder_path: String,
    app_handle: AppHandle,
    watcher_state: tauri::State<'_, WatcherState>,
    upload_queue: tauri::State<'_, UploadQueue>,
    upload_config: tauri::State<'_, UploadConfigState>,
    watched_folder: tauri::State<'_, WatchedFolderState>,
    generation: tauri::State<'_, WatchGenerationState>,
) -> Result<String, String> {
    match start_watching_off_the_async_runtime(
        folder_path.clone(),
        app_handle,
        watcher_state.inner().clone(),
        upload_queue.inner().clone(),
        upload_config.inner().clone(),
        watched_folder.inner().clone(),
        generation.inner().0.clone(),
    )
    .await?
    {
        WatchStartOutcome::Started => Ok(format!("Started watching: {folder_path}")),
        WatchStartOutcome::Superseded => Ok("Watch superseded by a newer request".to_string()),
    }
}

/// Starts a watch on a thread that is allowed to block. Starting one walks
/// the whole folder, which on a large folder takes long enough that doing it
/// on the async runtime would hold up the uploads, the heartbeat and the other
/// commands that share it.
#[doc(hidden)]
pub async fn start_watching_off_the_async_runtime<R: tauri::Runtime>(
    folder_path: String,
    app_handle: AppHandle<R>,
    watcher_state: WatcherState,
    upload_queue: UploadQueue,
    upload_config: UploadConfigState,
    watched_folder: WatchedFolderState,
    generation: WatchGeneration,
) -> Result<WatchStartOutcome, String> {
    // Claimed now rather than on the blocking thread, so requests supersede
    // each other in the order they were made
    let expected_generation = generation.fetch_add(1, Ordering::SeqCst) + 1;
    tauri::async_runtime::spawn_blocking(move || {
        start_watching_impl(
            folder_path,
            &app_handle,
            &watcher_state,
            &upload_queue,
            &upload_config,
            &watched_folder,
            &generation,
            expected_generation,
        )
    })
    .await
    .map_err(|e| format!("Failed to start watching: {e}"))?
}

/// What to call a change the watcher reported. The watcher's own word for it
/// is not relied on beyond "something happened to this path": macOS reports
/// several changes to one file as a single event carrying all of them (a file
/// deleted and written again arrives as created, removed and modified at
/// once), and a rename is reported as a change to both names. Whether the
/// path is there now settles it.
#[doc(hidden)]
pub fn change_type(kind: &notify::EventKind, exists: bool) -> &'static str {
    use notify::EventKind::{Create, Modify, Remove};
    match kind {
        Create(_) if exists => EVENT_TYPE_CREATED,
        Modify(_) | Remove(_) if exists => EVENT_TYPE_MODIFIED,
        Create(_) | Modify(_) | Remove(_) => EVENT_TYPE_DELETED,
        _ => EVENT_TYPE_OTHER,
    }
}

/// The path as it reads under the folder the user chose. macOS reports
/// changes by their real location, which differs from the chosen folder when
/// that is reached through a link (as `/tmp` and `/var` are); left alone, the
/// same file would be listed once as scanned and again as changed.
#[doc(hidden)]
pub fn under_chosen_folder(path: PathBuf, chosen: &Path, real: Option<&Path>) -> PathBuf {
    if path.starts_with(chosen) {
        return path;
    }
    match real.and_then(|real| path.strip_prefix(real).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => chosen.to_path_buf(),
        Some(rest) => chosen.join(rest),
        None => path,
    }
}

/// What the watcher callback hands to the thread that queues uploads.
enum Reported {
    /// The path is there. `appeared` says it was created, or renamed or moved
    /// to this name, which for a folder means the files inside it are new to
    /// the watched folder too.
    Changed { path: String, appeared: bool },
    /// The path is gone.
    Gone { path: String },
}

/// How long a folder that was walked is remembered, to not walk it again.
/// macOS has been seen to go on calling a folder created for several seconds.
const WALKED_FOLDER_MEMORY: Duration = Duration::from_secs(60);

/// The folders whose contents were queued a moment ago because they appeared.
///
/// macOS goes on describing a folder as created or renamed for a few seconds
/// afterwards, so a change to its permissions or times in that while arrives
/// looking like a second appearance. Walking a very large folder again for
/// each of those is the cost this avoids.
///
/// A folder is only skipped while it is the same folder (not another one that
/// took its name) and has not been reported gone in between, so one that is
/// moved out, added to, and moved back is walked again.
#[doc(hidden)]
#[derive(Default)]
pub struct WalkedFolders {
    folders: BTreeMap<PathBuf, (FolderIdentity, Instant)>,
    /// When the folders walked too long ago were last dropped. Done now and
    /// then, not on every appearance: copying in a tree of many folders would
    /// otherwise go through all of them once for each.
    swept: Option<Instant>,
}

/// What tells one folder from another that has the same path. Where the
/// platform gives nothing to go by, no folder is ever taken for one already
/// walked, and every appearance is walked.
#[cfg(unix)]
type FolderIdentity = (u64, u64);
#[cfg(not(unix))]
type FolderIdentity = ();

#[cfg(unix)]
fn folder_identity(path: &Path) -> Option<FolderIdentity> {
    use std::os::unix::fs::MetadataExt;
    let details = fs::metadata(path).ok()?;
    Some((details.dev(), details.ino()))
}

#[cfg(not(unix))]
fn folder_identity(_path: &Path) -> Option<FolderIdentity> {
    None
}

impl WalkedFolders {
    /// Whether to walk the folder that has appeared at `path`; if so, it is
    /// remembered as walked from now. Only to be asked about folders, so that
    /// the files of a large copy are not all remembered too.
    pub fn should_walk(&mut self, path: &str) -> bool {
        let now = Instant::now();
        let remembered = |walked: Instant| now.duration_since(walked) < WALKED_FOLDER_MEMORY;
        if self.swept.is_none_or(|swept| !remembered(swept)) {
            self.folders.retain(|_, (_, walked)| remembered(*walked));
            self.swept = Some(now);
        }
        let path = PathBuf::from(path);
        let Some(identity) = folder_identity(&path) else {
            return true;
        };
        match self.folders.get(&path) {
            Some((walked, at)) if *walked == identity && remembered(*at) => false,
            _ => {
                self.folders.insert(path, (identity, now));
                true
            }
        }
    }

    /// Forget `path` and everything inside it: it has been reported gone.
    pub fn forget(&mut self, path: &str) {
        let gone = Path::new(path);
        let inside: Vec<PathBuf> = self
            .folders
            .range::<Path, _>((Bound::Included(gone), Bound::Unbounded))
            .take_while(|(walked, _)| walked.starts_with(gone))
            .map(|(walked, _)| walked.clone())
            .collect();
        for walked in inside {
            self.folders.remove(&walked);
        }
    }
}

/// Whether the watcher is saying a path came to be under this name: it was
/// created, or renamed or moved to here. The other changes it reports (to a
/// path's content or its details, or that this is the name it was renamed
/// from) leave what is inside a folder where it was.
#[doc(hidden)]
pub fn is_create_or_rename(kind: &notify::EventKind) -> bool {
    use notify::event::{ModifyKind, RenameMode};
    use notify::EventKind::{Create, Modify};
    match kind {
        Create(_) => true,
        Modify(ModifyKind::Name(mode)) => *mode != RenameMode::From,
        _ => false,
    }
}

// Public (doc-hidden) so integration tests can exercise the supersede logic
#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub fn start_watching_impl<R: tauri::Runtime>(
    folder_path: String,
    app_handle: &AppHandle<R>,
    watcher_state: &WatcherState,
    upload_queue: &UploadQueue,
    upload_config: &UploadConfigState,
    watched_folder: &WatchedFolderState,
    generation: &WatchGeneration,
    expected_generation: u64,
) -> Result<WatchStartOutcome, String> {
    let is_superseded = || generation.load(Ordering::SeqCst) != expected_generation;

    // Stop any existing watcher — checked under the lock so a stale start can
    // never tear down a watcher that a newer request has already installed
    {
        let mut watcher = watcher_state.lock();
        if is_superseded() {
            return Ok(WatchStartOutcome::Superseded);
        }
        *watcher = None;
    }

    // Drop backlog entries and upload statuses from any previously watched
    // folder, matching the frontend clearing its own when the folder changes
    clear_folder_activity(app_handle);

    let app_handle_clone = app_handle.clone();
    let folder_path_clone = folder_path.clone();
    let chosen_folder = PathBuf::from(&folder_path);
    let real_folder = fs::canonicalize(&chosen_folder).ok();

    // Channel to move work off the watcher callback thread so it never blocks
    let (watcher_tx, mut watcher_rx) =
        tokio::sync::mpsc::unbounded_channel::<Reported>();

    // Create file watcher — callback only emits the event and sends to the channel,
    // never blocks on queue/config locks
    let mut watcher = notify::recommended_watcher(move |res: Result<Event, notify::Error>| {
        let event = match res {
            Ok(event) => event,
            Err(e) => {
                log::error!("File watcher error: {e}");
                return;
            }
        };

        // Linux also reports a file being opened, read and closed. None of
        // those is a change, and the close that follows every write would
        // otherwise be the last thing the window hears about the file.
        if matches!(event.kind, notify::EventKind::Access(_)) {
            return;
        }

        for path in event.paths {
            let path = under_chosen_folder(path, &chosen_folder, real_folder.as_deref());
            let exists = !matches!(
                path.symlink_metadata(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound
            );
            let event_type = change_type(&event.kind, exists);
            let appeared = exists && is_create_or_rename(&event.kind);
            let file_path = path.to_string_lossy().to_string();

            // Noted for the frontend straight away — never blocked by queue locks
            record_file_change(
                &app_handle_clone,
                FileChangeEvent {
                    path: file_path.clone(),
                    event_type: event_type.to_string(),
                    timestamp: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |elapsed| elapsed.as_secs()),
                },
            );

            // Queue for upload via channel (non-blocking send)
            if event_type == EVENT_TYPE_CREATED || event_type == EVENT_TYPE_MODIFIED {
                let _ = watcher_tx.send(Reported::Changed {
                    path: file_path,
                    appeared,
                });
            } else if event_type == EVENT_TYPE_DELETED {
                let _ = watcher_tx.send(Reported::Gone { path: file_path });
            }
        }
    })
    .map_err(|e| format!("Failed to create watcher: {e}"))?;

    // Start watching before the scan, not after it: a file created while a
    // long scan is running, in a folder the scan has already passed, is seen
    // by neither if the watcher starts later. Its events wait in the channel
    // until the watch is committed below.
    watcher
        .watch(Path::new(&folder_path), RecursiveMode::Recursive)
        .map_err(|e| format!("Failed to watch folder: {e}"))?;

    // Scan the folder without touching the upload queue. Enqueueing is
    // deferred until after the commit point below, so a start that is
    // superseded mid-scan (the user stopped or picked another folder) leaves
    // no uploads behind.
    let files = match scan_folder_contents(&folder_path, app_handle, &is_superseded)? {
        Some(files) => files,
        None => {
            log::info!("Initial scan of {folder_path} superseded before it finished; discarding");
            return Ok(WatchStartOutcome::Superseded);
        }
    };

    // Install the watcher, record the watched folder in memory, and persist it
    // so watching resumes automatically on the next launch (e.g. autostart
    // after a reboot). All three happen under the watcher lock, after checking
    // that no newer start/stop request arrived while the initial scan ran —
    // otherwise a slow scan would silently undo the user's later action.
    {
        let mut watcher_guard = watcher_state.lock();
        if is_superseded() {
            log::info!("Watch start for {folder_path} was superseded before it finished; discarding");
            return Ok(WatchStartOutcome::Superseded);
        }
        *watcher_guard = Some(watcher);
        *watched_folder.lock() = Some(folder_path.clone());
        let _ = app_handle.emit(WATCHED_FOLDER_CHANGED_EVENT, Some(&folder_path));
        if let Ok(store) = app_handle.store(SETTINGS_STORE_FILENAME) {
            store.set(WATCHED_FOLDER_STORE_KEY, serde_json::json!(folder_path));
        }
    }

    // The watch is committed: start queueing what the watcher reports,
    // including anything it saw during the scan. Until now those events only
    // waited in the channel, so a superseded start queued none of them.
    {
        let queue = upload_queue.clone();
        let config = upload_config.clone();
        let app = app_handle.clone();
        let generation = generation.clone();
        // On a thread that may block: queueing a file reads its details from
        // disk, and a burst of changes would otherwise do that on the async
        // runtime. The thread ends when the watcher, and with it the sending
        // side of the channel, is dropped.
        tauri::async_runtime::spawn_blocking(move || {
            let is_superseded = || generation.load(Ordering::SeqCst) != expected_generation;
            let mut walked = WalkedFolders::default();
            while let Some(reported) = watcher_rx.blocking_recv() {
                // Channel events may still be in flight when a stop or a newer
                // start drops this watcher. Once this watch is no longer the
                // newest request, drop them instead of queueing uploads for a
                // folder the user left.
                if is_superseded() {
                    break;
                }
                let (file_path, appeared) = match reported {
                    Reported::Changed { path, appeared } => (path, appeared),
                    Reported::Gone { path } => {
                        walked.forget(&path);
                        continue;
                    }
                };
                // Only for a folder that has just appeared under this name: a
                // later change to the folder itself (its permissions, say)
                // must not walk what may be a very large folder again.
                if appeared && Path::new(&file_path).is_dir() && walked.should_walk(&file_path) {
                    queue_files_in_new_folder(
                        &file_path,
                        &folder_path_clone,
                        &queue,
                        &config,
                        &app,
                        &is_superseded,
                    );
                }
                add_to_upload_queue_sync(file_path, folder_path_clone.clone(), &queue, &config, &app);
            }
        });
    }

    // The watch is committed; now queue the scanned files for upload. A stop
    // or newer start arriving mid-enqueue aborts the remainder, the same way
    // it would have aborted the scan.
    enqueue_scanned_files(
        files,
        &folder_path,
        upload_queue,
        upload_config,
        app_handle,
        &is_superseded,
    );

    Ok(WatchStartOutcome::Started)
}

/// Walk the folder depth-first, emitting `file_change` events for the UI, and
/// collect the files found — without queueing anything for upload yet, so an
/// aborted start has no upload side effects. Returns `Ok(None)` if a newer
/// start/stop request arrived mid-walk (checked per entry, so a stop during a
/// large scan takes effect almost immediately).
///
/// Only a watched folder that cannot be read at all is an error. A subfolder
/// that cannot be read is skipped, so one locked or protected folder does not
/// stop everything beside it from syncing.
#[doc(hidden)]
pub fn scan_folder_contents<R: tauri::Runtime>(
    folder_path: &str,
    app_handle: &AppHandle<R>,
    is_superseded: &impl Fn() -> bool,
) -> Result<Option<Vec<String>>, String> {
    walk_folder(folder_path, folder_path, EVENT_TYPE_INITIAL, app_handle, is_superseded)
}

/// The walk behind [`scan_folder_contents`], of `walk_path`: the watched
/// folder `folder_path` itself, or a folder somewhere inside it. What it
/// finds is reported to the window as `event_type`.
fn walk_folder<R: tauri::Runtime>(
    walk_path: &str,
    folder_path: &str,
    event_type: &str,
    app_handle: &AppHandle<R>,
    is_superseded: &impl Fn() -> bool,
) -> Result<Option<Vec<String>>, String> {
    let root = PathBuf::from(walk_path);
    let mut files = Vec::new();
    let mut dirs_to_visit = vec![root.clone()];
    // Folders already walked, by their real location, so a link that points
    // back up the tree is not followed round and round.
    let mut visited = HashSet::new();
    let real_root = fs::canonicalize(&root).ok();
    if let Some(real_root) = &real_root {
        visited.insert(real_root.clone());
    }
    // Walking a folder inside the watched folder, a link may lead out of it
    // to somewhere else in the watched folder, which the initial scan has
    // been through and this walk has not: a folder the new one is inside
    // (`new/back -> ..`), or one beside it. Following it would list files that
    // are already there a second time, as new ones, under the link.
    let real_watched = if walk_path == folder_path {
        None
    } else {
        fs::canonicalize(folder_path).ok()
    };
    let leads_elsewhere_in_watched_folder = |real: &Path| match (&real_root, &real_watched) {
        (Some(real_root), Some(real_watched)) => {
            real_root.starts_with(real) || (real.starts_with(real_watched) && !real.starts_with(real_root))
        }
        _ => false,
    };

    while let Some(dir) = dirs_to_visit.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if dir == root => {
                return Err(format!("Failed to read directory {dir:?}: {e}"));
            }
            Err(e) => {
                log::warn!("Skipping folder that cannot be read {dir:?}: {e}");
                continue;
            }
        };

        // The operating system lists a folder in no particular order; sorting
        // makes the file list and the order of uploads the same on every run.
        let mut entries: Vec<fs::DirEntry> = entries.flatten().collect();
        entries.sort_by_key(|entry| entry.file_name());

        for entry in entries {
            if is_superseded() {
                return Ok(None);
            }
            let path = entry.path();
            let file_change = FileChangeEvent {
                path: path.to_string_lossy().to_string(),
                event_type: event_type.to_string(),
                timestamp: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |elapsed| elapsed.as_secs()),
            };
            record_file_change(app_handle, file_change);

            if path.is_dir() {
                let relative_path = upload::get_relative_path(&path.to_string_lossy(), folder_path);
                upload::emit_file_upload_status(&relative_path, upload::STATUS_DIRECTORY, None, app_handle);
                let is_link = entry.file_type().is_ok_and(|kind| kind.is_symlink());
                let already_walked = is_link
                    && fs::canonicalize(&path)
                        .is_ok_and(|real| leads_elsewhere_in_watched_folder(&real) || !visited.insert(real));
                if already_walked {
                    log::warn!("Not following {path:?}: it links to a folder already scanned");
                } else {
                    if !is_link {
                        if let Ok(real) = fs::canonicalize(&path) {
                            visited.insert(real);
                        }
                    }
                    dirs_to_visit.push(path);
                }
            } else {
                files.push(path.to_string_lossy().to_string());
            }
        }
    }

    Ok(Some(files))
}

/// Queue the files collected by the initial scan, aborting the remainder if a
/// newer start/stop request arrives mid-way.
#[doc(hidden)]
pub fn enqueue_scanned_files<R: tauri::Runtime>(
    files: Vec<String>,
    folder_path: &str,
    upload_queue: &UploadQueue,
    upload_config: &UploadConfigState,
    app_handle: &AppHandle<R>,
    is_superseded: &impl Fn() -> bool,
) {
    enqueue_files(
        files,
        folder_path,
        upload_queue,
        upload_config,
        EVENT_TYPE_INITIAL,
        app_handle,
        is_superseded,
    );
}

fn enqueue_files<R: tauri::Runtime>(
    files: Vec<String>,
    folder_path: &str,
    upload_queue: &UploadQueue,
    upload_config: &UploadConfigState,
    event_type: &str,
    app_handle: &AppHandle<R>,
    is_superseded: &impl Fn() -> bool,
) {
    let total = files.len();
    for (queued, file) in files.into_iter().enumerate() {
        if is_superseded() {
            log::info!(
                "Watch of {folder_path} superseded; skipped queueing {} of {total} scanned files",
                total - queued
            );
            return;
        }
        add_to_upload_queue_with_event_type(
            file,
            folder_path.to_string(),
            upload_queue,
            upload_config,
            event_type,
            app_handle,
        );
    }
}

/// Queue the files inside a folder that has just appeared in the watched
/// folder `folder_path`. A folder that is moved or renamed is reported by the
/// operating system as one change, to the folder; the files that came with it
/// are not reported at all, and without this would wait for the next full
/// scan. Does nothing if `path` is not a folder.
///
/// The files count as new, not as found by the initial scan: they were not in
/// the watched folder before, so "ignore existing files" does not cover them.
///
/// Walks the folder, so call it from a thread that may block.
#[doc(hidden)]
pub fn queue_files_in_new_folder<R: tauri::Runtime>(
    path: &str,
    folder_path: &str,
    upload_queue: &UploadQueue,
    upload_config: &UploadConfigState,
    app_handle: &AppHandle<R>,
    is_superseded: &impl Fn() -> bool,
) {
    let folder = Path::new(path);
    if !folder.is_dir() {
        return;
    }
    if links_to_a_folder_it_is_inside(folder) {
        log::warn!("Not following {folder:?}: it links to a folder it is inside");
        return;
    }
    match walk_folder(path, folder_path, EVENT_TYPE_CREATED, app_handle, is_superseded) {
        Ok(Some(files)) => enqueue_files(
            files,
            folder_path,
            upload_queue,
            upload_config,
            EVENT_TYPE_CREATED,
            app_handle,
            is_superseded,
        ),
        Ok(None) => log::info!("Watch of {folder_path} superseded; not queueing files in {path}"),
        Err(e) => log::warn!("Could not look inside new folder {path}: {e}"),
    }
}

/// Whether this is a link to one of the folders it sits in. The initial scan
/// never follows such a link, having walked the folder it points to on the
/// way down; walked on its own it would list all of that folder a second time.
fn links_to_a_folder_it_is_inside(folder: &Path) -> bool {
    if !folder.symlink_metadata().is_ok_and(|details| details.is_symlink()) {
        return false;
    }
    let (Some(parent), Ok(target)) = (folder.parent(), fs::canonicalize(folder)) else {
        return false;
    };
    fs::canonicalize(parent).is_ok_and(|parent| parent.starts_with(target))
}

#[tauri::command]
async fn stop_watching(
    watcher_state: tauri::State<'_, WatcherState>,
    watched_folder: tauri::State<'_, WatchedFolderState>,
    generation: tauri::State<'_, WatchGenerationState>,
    app_handle: AppHandle,
) -> Result<String, String> {
    // Invalidate any in-flight start before clearing, so a start that is still
    // scanning cannot re-install itself after this stop completes
    generation.inner().0.fetch_add(1, Ordering::SeqCst);
    {
        let mut watcher = watcher_state.lock();
        *watcher = None;
    }
    *watched_folder.lock() = None;
    let _ = app_handle.emit(WATCHED_FOLDER_CHANGED_EVENT, None::<String>);

    // Match the frontend, which clears its file list and statuses on stop
    clear_folder_activity(&app_handle);

    // The user explicitly stopped watching, so don't resume on next launch
    if let Ok(store) = app_handle.store(SETTINGS_STORE_FILENAME) {
        let _ = store.delete(WATCHED_FOLDER_STORE_KEY);
    }

    Ok("Stopped watching".to_string())
}

#[tauri::command]
fn get_watched_folder(
    watched_folder: tauri::State<'_, WatchedFolderState>,
) -> Result<Option<String>, String> {
    Ok(watched_folder.lock().clone())
}

#[tauri::command]
fn get_file_change_backlog(
    log: tauri::State<'_, FileChangeLog>,
) -> Result<Vec<FileChangeEvent>, String> {
    // Newest first, matching the frontend's display order
    Ok(log.lock().iter().rev().cloned().collect())
}

fn get_device_id_path(app_handle: &AppHandle) -> Result<PathBuf, String> {
    let app_data_dir = app_handle
        .path()
        .app_data_dir()
        .map_err(|e| format!("Failed to get app data directory: {e}"))?;

    if !app_data_dir.exists() {
        fs::create_dir_all(&app_data_dir)
            .map_err(|e| format!("Failed to create app directory: {e}"))?;
    }

    Ok(app_data_dir.join(DEVICE_ID_FILENAME))
}

fn get_device_id(app_handle: &AppHandle) -> Result<String, String> {
    let id_file_path = get_device_id_path(app_handle)?;

    if id_file_path.exists() {
        fs::read_to_string(&id_file_path).map_err(|e| format!("Failed to read device ID file: {e}"))
    } else {
        let new_id = Uuid::new_v4().to_string();
        fs::write(&id_file_path, &new_id)
            .map_err(|e| format!("Failed to write device ID file: {e}"))?;
        Ok(new_id)
    }
}

fn get_device_fingerprint() -> Result<String, String> {
    let machine_id = machine_uid::get().map_err(|e| format!("Failed to get machine ID: {e}"))?;

    let mut hasher = Sha256::new();
    hasher.update(machine_id.as_bytes());
    let result = hasher.finalize();

    Ok(format!("{result:x}"))
}

#[tauri::command]
fn get_device_info(app_handle: AppHandle) -> Result<DeviceInfo, String> {
    let mut sys = System::new();
    sys.refresh_cpu_list(CpuRefreshKind::default());
    sys.refresh_memory();

    let device_id = get_device_id(&app_handle)?;
    let device_fingerprint = get_device_fingerprint()?;

    let hostname = System::host_name().unwrap_or_else(|| "Unknown".to_string());

    let platform = if cfg!(target_os = "windows") {
        "Windows"
    } else if cfg!(target_os = "macos") {
        "macOS"
    } else if cfg!(target_os = "linux") {
        "Linux"
    } else {
        "Unknown"
    };

    let arch = if cfg!(target_arch = "x86_64") {
        "x64"
    } else if cfg!(target_arch = "aarch64") {
        "arm64"
    } else if cfg!(target_arch = "x86") {
        "x86"
    } else {
        std::env::consts::ARCH
    };

    let release = System::os_version().unwrap_or_else(|| "Unknown".to_string());

    Ok(DeviceInfo {
        hostname,
        platform: platform.to_string(),
        release,
        arch: arch.to_string(),
        cpus: sys.cpus().len(),
        total_memory: sys.total_memory() / BYTES_TO_GB_DIVISOR, // Convert to GB
        os_type: platform.to_string(),
        device_id,
        device_fingerprint,
    })
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn start_heartbeat_service(
    url: String,
    token: String,
    app_handle: AppHandle,
    http_client: tauri::State<'_, SharedHttpClient>,
    heartbeat_state: tauri::State<'_, HeartbeatState>,
    heartbeat_status_state: tauri::State<'_, HeartbeatStatusState>,
    heartbeat_task_state: tauri::State<'_, HeartbeatTaskState>,
    upload_config: tauri::State<'_, UploadConfigState>,
) -> Result<String, String> {
    // Get device info to build heartbeat config
    let device_info = get_device_info(app_handle.clone())?;
    let app_version = app_handle.package_info().version.to_string();

    // Get server URL from upload config
    let server_url = {
        let config = upload_config.lock();
        config.server_url.clone()
    };

    let full_url = format!("{server_url}{url}");

    let config = HeartbeatConfig {
        url: full_url,
        token,
        device_fingerprint: device_info.device_fingerprint,
        app_version,
    };

    start_heartbeat(
        config,
        http_client.inner().clone(),
        heartbeat_state.inner().clone(),
        heartbeat_status_state.inner().clone(),
        heartbeat_task_state.inner().clone(),
        app_handle,
    )
    .await?;

    Ok("Heartbeat started".to_string())
}

#[tauri::command]
async fn stop_heartbeat_service(
    heartbeat_state: tauri::State<'_, HeartbeatState>,
    heartbeat_status_state: tauri::State<'_, HeartbeatStatusState>,
    heartbeat_task_state: tauri::State<'_, HeartbeatTaskState>,
) -> Result<String, String> {
    stop_heartbeat(
        heartbeat_state.inner().clone(),
        heartbeat_status_state.inner().clone(),
        heartbeat_task_state.inner().clone(),
    )
    .await?;

    Ok("Heartbeat stopped".to_string())
}

#[tauri::command]
async fn get_heartbeat_status_command(
    heartbeat_status_state: tauri::State<'_, HeartbeatStatusState>,
) -> Result<HeartbeatStatus, String> {
    Ok(get_heartbeat_status(heartbeat_status_state.inner().clone()).await)
}

#[tauri::command]
async fn update_heartbeat_token(
    new_token: String,
    http_client: tauri::State<'_, SharedHttpClient>,
    heartbeat_state: tauri::State<'_, HeartbeatState>,
    heartbeat_status_state: tauri::State<'_, HeartbeatStatusState>,
    heartbeat_task_state: tauri::State<'_, HeartbeatTaskState>,
    app_handle: AppHandle,
) -> Result<String, String> {
    let current_config = {
        let state = heartbeat_state.inner().lock().await;
        state.clone()
    };

    if let Some(mut config) = current_config {
        config.token = new_token;
        update_heartbeat_config(
            config,
            http_client.inner().clone(),
            heartbeat_state.inner().clone(),
            heartbeat_status_state.inner().clone(),
            heartbeat_task_state.inner().clone(),
            app_handle,
        )
        .await?;
        Ok("Heartbeat token updated".to_string())
    } else {
        Err("No active heartbeat to update".to_string())
    }
}

struct QuitFlag(AtomicBool);

#[doc(hidden)]
pub fn app_builder() -> tauri::Builder<tauri::Wry> {
    let watcher_state: WatcherState = Arc::new(Mutex::new(None));
    let watched_folder_state: WatchedFolderState = Arc::new(Mutex::new(None));
    let watch_generation: WatchGeneration = Arc::new(AtomicU64::new(0));
    let file_change_log = FileChangeLog::default();
    let upload_status_log = UploadStatusLog::default();
    let upload_queue = UploadQueue::default();
    let upload_queue_generation = UploadQueueGeneration::default();
    let upload_config: UploadConfigState = Arc::new(Mutex::new(UploadConfig::default()));
    let upload_progress: UploadProgressState = Arc::new(Mutex::new(UploadProgress {
        total_queued: 0,
        total_uploaded: 0,
        total_failed: 0,
        in_flight: 0,
        current_uploading: None,
        last_error: None,
    }));
    let session_context: SessionContextState = Arc::new(Mutex::new(SessionContext::default()));
    let http_client = create_shared_client();
    let heartbeat_state: HeartbeatState = Arc::new(tokio::sync::Mutex::new(None));
    let heartbeat_status_state: HeartbeatStatusState =
        Arc::new(tokio::sync::Mutex::new(HeartbeatStatus {
            status: None,
            is_loading: false,
            error: None,
        }));
    let heartbeat_task_state: HeartbeatTaskState = Arc::new(tokio::sync::Mutex::new(None));

    let builder = tauri::Builder::default();

    // A second launch (e.g. clicking the shortcut while the autostarted
    // instance is running) focuses the existing window instead of spawning a
    // duplicate watcher/uploader. Release-only so `pnpm tauri dev` can still
    // run alongside the installed app.
    #[cfg(not(debug_assertions))]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
        if let Some(window) = app.get_webview_window("main") {
            show_main_window(&window);
        }
    }));

    builder
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .plugin(tauri_plugin_log::Builder::new().build())
        .plugin(tauri_plugin_store::Builder::new().build())
        .plugin(tauri_plugin_http::init())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_fs::init())
        .manage(QuitFlag(AtomicBool::new(false)))
        .manage(watcher_state.clone())
        .manage(watched_folder_state.clone())
        .manage(WatchGenerationState(watch_generation.clone()))
        .manage(file_change_log.clone())
        .manage(upload_status_log.clone())
        .manage(http_client.clone())
        .manage(upload_queue.clone())
        .manage(upload_queue_generation.clone())
        .manage(upload_config.clone())
        .manage(upload_progress.clone())
        .manage(session_context.clone())
        .manage(heartbeat_state.clone())
        .manage(heartbeat_status_state.clone())
        .manage(heartbeat_task_state.clone())
        .invoke_handler(tauri::generate_handler![
            start_watching,
            stop_watching,
            get_watched_folder,
            get_file_change_backlog,
            get_upload_status_backlog,
            get_device_info,
            get_upload_config,
            set_upload_config,
            get_upload_progress,
            clear_upload_queue,
            get_queue_size,
            trigger_manual_upload,
            start_heartbeat_service,
            stop_heartbeat_service,
            get_heartbeat_status_command,
            update_heartbeat_token,
            get_session_context,
            set_session_context,
            clear_session_context,
            get_org_members,
            run_network_diagnostics
        ])
        .setup(move |app| {
            // Restore session context from store
            let restored_ctx = restore_session_context(app.handle());
            *session_context.lock() = restored_ctx;

            // Restore persisted upload config (ignored patterns, delays, etc.)
            // so headless resume below runs with the user's saved settings
            if let Some(cfg) = restore_upload_config(app.handle()) {
                *upload_config.lock() = cfg;
            }

            // Start the upload processor in the background
            let upload_queue_clone = upload_queue.clone();
            let upload_queue_generation = upload_queue_generation.clone();
            let upload_config_clone = upload_config.clone();
            let upload_progress_clone = upload_progress.clone();
            let session_context_clone = session_context.clone();
            let http_client_clone = http_client.clone();
            let app_handle = app.handle().clone();
            let upload_options = UploadOptions {
                hash_cache_path: app
                    .path()
                    .app_data_dir()
                    .ok()
                    .map(|dir| dir.join(HASH_CACHE_FILENAME)),
                ..UploadOptions::default()
            };

            tauri::async_runtime::spawn(async move {
                process_upload_queue(
                    upload_queue_clone,
                    upload_queue_generation,
                    upload_config_clone,
                    upload_progress_clone,
                    session_context_clone,
                    http_client_clone,
                    app_handle,
                    upload_options,
                )
                .await;
            });

            // Resume watching the folder that was being watched when the app
            // last ran (e.g. autostart after a reboot), so sync continues
            // without user interaction. The initial scan re-checks every file
            // against the server, which also picks up changes made while the
            // app was not running.
            let persisted_folder = app
                .handle()
                .store(SETTINGS_STORE_FILENAME)
                .ok()
                .and_then(|s| s.get(WATCHED_FOLDER_STORE_KEY))
                .and_then(|v| v.as_str().map(String::from));

            if let Some(folder) = persisted_folder {
                if Path::new(&folder).is_dir() {
                    // Publish the folder before the scan finishes so the
                    // frontend sees it as watched as soon as the webview loads
                    *watched_folder_state.lock() = Some(folder.clone());

                    let app_handle = app.handle().clone();
                    let watcher_state = watcher_state.clone();
                    let watched_folder_state = watched_folder_state.clone();
                    let upload_queue = upload_queue.clone();
                    let upload_config = upload_config.clone();
                    let generation = watch_generation.clone();
                    let expected_generation =
                        watch_generation.fetch_add(1, Ordering::SeqCst) + 1;
                    tauri::async_runtime::spawn_blocking(move || {
                        match start_watching_impl(
                            folder.clone(),
                            &app_handle,
                            &watcher_state,
                            &upload_queue,
                            &upload_config,
                            &watched_folder_state,
                            &generation,
                            expected_generation,
                        ) {
                            Ok(WatchStartOutcome::Started) => {
                                log::info!("Resumed watching {folder} after restart");
                                let _ = app_handle.emit("watch_resumed", &folder);
                            }
                            Ok(WatchStartOutcome::Superseded) => {
                                log::info!(
                                    "Resume of {folder} superseded by a user start/stop request"
                                );
                            }
                            Err(e) => {
                                log::error!("Failed to resume watching {folder}: {e}");
                                // Only roll back if no newer start/stop request
                                // owns the watch state by now
                                if generation.load(Ordering::SeqCst) == expected_generation {
                                    *watched_folder_state.lock() = None;
                                    let _ = app_handle.emit("watch_resume_failed", &folder);
                                }
                            }
                        }
                    });
                } else {
                    // Keep the stored path so a temporarily unavailable folder
                    // (e.g. an unmounted drive) is retried on the next launch
                    log::warn!("Not resuming watch: folder does not exist: {folder}");
                }
            }

            // Build system tray
            let show_i = MenuItem::with_id(app, "show", "Show", true, None::<&str>)?;
            let quit_i = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_i, &quit_i])?;

            let tray = TrayIconBuilder::new()
                .icon(app.default_window_icon().expect("default window icon must be set in tauri.conf.json").clone())
                .tooltip("Labric Sync")
                .menu(&menu)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => {
                        if let Some(window) = app.get_webview_window("main") {
                            show_main_window(&window);
                        }
                    }
                    "quit" => {
                        if let Some(flag) = app.try_state::<QuitFlag>() {
                            flag.0.store(true, Ordering::SeqCst);
                        }
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        let app = tray.app_handle();
                        if let Some(window) = app.get_webview_window("main") {
                            show_main_window(&window);
                        }
                    }
                })
                .build(app)?;

            let _ = tray.set_tooltip(Some("Labric Sync"));

            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app = app_builder()
        .build(tauri::generate_context!())
        .expect("error while building tauri application");

    app.run(|_app_handle, event| match &event {
        tauri::RunEvent::ExitRequested { api, .. } => {
            if let Some(flag) = _app_handle.try_state::<QuitFlag>() {
                if flag.0.load(Ordering::SeqCst) {
                    return;
                }
            }
            api.prevent_exit();
        }
        #[cfg(target_os = "macos")]
        tauri::RunEvent::Reopen { .. } => {
            if let Some(window) = _app_handle.get_webview_window("main") {
                show_main_window(&window);
            }
        }
        _ => {}
    });
}
