//! What the window shows about files: each one's latest change, its upload
//! status, and the upload totals.
//!
//! A large folder produces these far faster than a window can draw them (the
//! first scan alone reports every file twice), so they are not sent one by
//! one. Each is noted here, and a short moment later everything noted since
//! the last send goes out together: the latest per file, and no more files
//! than the window keeps.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use log::warn;
use parking_lot::Mutex;
use tauri::{AppHandle, Emitter, Manager, Runtime};

use crate::keyed_queue::{Keyed, KeyedQueue};
use crate::upload::{FileUploadStatus, UploadProgress};
use crate::FileChangeEvent;

/// Carries a list of [`FileChangeEvent`], oldest first, one per path.
pub const FILE_CHANGES_EVENT: &str = "file_changes";
/// Carries a list of [`FileUploadStatus`], one per path.
pub const FILE_UPLOAD_STATUSES_EVENT: &str = "file_upload_statuses";
/// Carries the latest [`UploadProgress`].
pub const UPLOAD_PROGRESS_EVENT: &str = "upload_progress";

/// How long activity is gathered before it is sent: short enough to look
/// live, long enough that a busy folder sends about ten times a second.
#[doc(hidden)]
pub const ACTIVITY_SEND_INTERVAL: Duration = Duration::from_millis(100);

// Matches the frontend's file-change list cap
#[doc(hidden)]
pub const MAX_FILE_CHANGE_LOG: usize = 500;
// Matches the frontend's upload-status cap
#[doc(hidden)]
pub const MAX_UPLOAD_STATUS_LOG: usize = 1000;

// Recent file-change events, oldest first, one entry per path. Tauri drops
// events emitted before the webview has registered listeners (e.g. the whole
// initial scan of a watch resumed at startup), so the frontend replays this
// backlog on mount via get_file_change_backlog.
#[doc(hidden)]
pub type FileChangeLog = Arc<Mutex<KeyedQueue<FileChangeEvent>>>;
// Latest status per relative path, the one that changed longest ago first so
// it is the one evicted. Replayed by the frontend on mount for the same
// reason, via get_upload_status_backlog.
#[doc(hidden)]
pub type UploadStatusLog = Arc<Mutex<KeyedQueue<FileUploadStatus>>>;

impl Keyed for FileChangeEvent {
    fn key(&self) -> &str {
        &self.path
    }
}

impl Keyed for FileUploadStatus {
    fn key(&self) -> &str {
        &self.relative_path
    }
}

#[derive(Default)]
struct Unsent {
    changes: KeyedQueue<FileChangeEvent>,
    statuses: KeyedQueue<FileUploadStatus>,
    progress: Option<UploadProgress>,
}

/// Activity noted but not yet sent to the window.
#[derive(Default)]
struct Outbox {
    unsent: Mutex<Unsent>,
    send_scheduled: AtomicBool,
}

type OutboxState = Arc<Outbox>;

fn outbox<R: Runtime>(app_handle: &AppHandle<R>) -> OutboxState {
    if let Some(outbox) = app_handle.try_state::<OutboxState>() {
        return outbox.inner().clone();
    }
    // Only the first of two racing callers gets its outbox managed; both then
    // read back the same one.
    app_handle.manage(OutboxState::default());
    app_handle.state::<OutboxState>().inner().clone()
}

fn note<R: Runtime>(app_handle: &AppHandle<R>, add: impl FnOnce(&mut Unsent)) {
    let outbox = outbox(app_handle);
    add(&mut outbox.unsent.lock());
    if outbox.send_scheduled.swap(true, Ordering::SeqCst) {
        return;
    }
    let app_handle = app_handle.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(ACTIVITY_SEND_INTERVAL).await;
        // Cleared before sending, so anything noted from here on schedules
        // the next send rather than being left behind.
        outbox.send_scheduled.store(false, Ordering::SeqCst);
        send(&app_handle, &outbox);
    });
}

fn send<R: Runtime>(app_handle: &AppHandle<R>, outbox: &Outbox) {
    let unsent = std::mem::take(&mut *outbox.unsent.lock());
    if !unsent.changes.is_empty() {
        let changes: Vec<&FileChangeEvent> = unsent.changes.iter().collect();
        if let Err(e) = app_handle.emit(FILE_CHANGES_EVENT, changes) {
            warn!("Failed to emit file changes: {e}");
        }
    }
    if !unsent.statuses.is_empty() {
        let statuses: Vec<&FileUploadStatus> = unsent.statuses.iter().collect();
        if let Err(e) = app_handle.emit(FILE_UPLOAD_STATUSES_EVENT, statuses) {
            warn!("Failed to emit file upload statuses: {e}");
        }
    }
    if let Some(progress) = unsent.progress {
        let _ = app_handle.emit(UPLOAD_PROGRESS_EVENT, progress);
    }
}

/// Sends whatever has been noted without waiting out the interval.
#[doc(hidden)]
pub fn send_activity_now<R: Runtime>(app_handle: &AppHandle<R>) {
    send(app_handle, &outbox(app_handle));
}

pub fn record_file_change<R: Runtime>(app_handle: &AppHandle<R>, event: FileChangeEvent) {
    // Recorded before it is sent, so a frontend mounting at the same moment
    // sees the change either live or in the backlog, never neither.
    if let Some(log) = app_handle.try_state::<FileChangeLog>() {
        let mut log = log.lock();
        log.push_back(event.clone());
        log.keep_newest(MAX_FILE_CHANGE_LOG);
    }
    note(app_handle, |unsent| {
        unsent.changes.push_back(event);
        unsent.changes.keep_newest(MAX_FILE_CHANGE_LOG);
    });
}

/// Forgets the file changes and upload statuses of a folder that is no
/// longer watched, including any not yet sent, matching the frontend clearing
/// its own. Statuses go by a file's path inside the watched folder, so one
/// left behind would show against a file of the same name in the next folder.
///
/// The upload totals are not a folder's, and are left alone.
pub fn clear_folder_activity<R: Runtime>(app_handle: &AppHandle<R>) {
    if let Some(log) = app_handle.try_state::<FileChangeLog>() {
        log.lock().clear();
    }
    if let Some(log) = app_handle.try_state::<UploadStatusLog>() {
        log.lock().clear();
    }
    let outbox = outbox(app_handle);
    let mut unsent = outbox.unsent.lock();
    unsent.changes.clear();
    unsent.statuses.clear();
}

pub fn record_upload_status<R: Runtime>(app_handle: &AppHandle<R>, status: FileUploadStatus) {
    if let Some(log) = app_handle.try_state::<UploadStatusLog>() {
        let mut log = log.lock();
        log.push_back(status.clone());
        log.keep_newest(MAX_UPLOAD_STATUS_LOG);
    }
    // A status that changes again goes to the back, here, in the log above
    // and in the window alike. Sent in the order they last changed, gathered
    // statuses then leave the window holding exactly what it would hold had
    // each been sent on its own; a status that kept its first place could be
    // evicted by a newer file's and lose its final value.
    note(app_handle, |unsent| {
        unsent.statuses.push_back(status);
        unsent.statuses.keep_newest(MAX_UPLOAD_STATUS_LOG);
    });
}

pub fn record_upload_progress<R: Runtime>(app_handle: &AppHandle<R>, progress: &UploadProgress) {
    note(app_handle, |unsent| unsent.progress = Some(progress.clone()));
}
