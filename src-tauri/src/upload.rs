use base64::{engine::general_purpose, Engine as _};
use chrono::{DateTime, Utc};
use log::{debug, error, info, warn};
use serde::{Deserialize, Serialize};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager, Runtime};
use tauri_plugin_store::StoreExt;
use tokio::sync::Semaphore;
use tokio::time::sleep;

use futures::stream::{self, StreamExt};

use crate::activity::{record_upload_progress, record_upload_status, UploadStatusLog};
use crate::http_client::{
    check_response, check_sync_failure, check_sync_response, HttpFailure, SharedHttpClient,
    API_TIMEOUT,
};
use crate::keyed_queue::{Keyed, KeyedQueue};
use crate::sync_token::is_expired;
use crate::{WatchedFolderState, EVENT_TYPE_INITIAL, EVENT_TYPE_MODIFIED};

// Upload processing constants
const MAX_BATCH_SIZE: usize = 1000;
const QUEUE_POLL_INTERVAL: Duration = Duration::from_millis(200);
const MAX_RETRY_COUNT: u32 = 3;
const RETRY_DELAY: Duration = Duration::from_secs(5);
const DEFAULT_UPLOAD_DELAY_MS: u64 = 2000;
const DEFAULT_MAX_CONCURRENT_UPLOADS: usize = 5;
const BATCH_PROCESSING_DELAY: Duration = Duration::from_millis(100);
const DISABLED_CHECK_INTERVAL: Duration = Duration::from_millis(1000);

// File status constants
const STATUS_EXISTS: &str = "exists";
const STATUS_NEEDS_UPLOAD: &str = "needs_upload";
const STATUS_IGNORED: &str = "ignored";
pub const STATUS_DIRECTORY: &str = "directory";
const STATUS_QUEUED: &str = "queued";
const STATUS_UPLOADING: &str = "uploading";
const STATUS_UPLOADED: &str = "uploaded";
const STATUS_FAILED: &str = "failed";

// Store filename constant
pub const SETTINGS_STORE_FILENAME: &str = "settings.json";

// ── Data types ──────────────────────────────────────────────────────────

// serde(default) keeps a stored config readable when future versions add
// fields: missing fields fall back to Default instead of failing the whole
// deserialization and discarding the user's settings
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UploadConfig {
    pub enabled: bool,
    pub server_url: String,
    pub ignored_patterns: Vec<String>,
    pub upload_delay_ms: u64,
    pub max_concurrent_uploads: usize,
    pub ignore_existing_files: bool,
}

impl Default for UploadConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            server_url: option_env!("VITE_SERVER_URL")
                .unwrap_or("http://localhost:3000")
                .to_string(),
            ignored_patterns: vec![
                "*.tmp".to_string(),
                ".git/**".to_string(),
                "node_modules/**".to_string(),
                ".DS_Store".to_string(),
            ],
            upload_delay_ms: DEFAULT_UPLOAD_DELAY_MS,
            max_concurrent_uploads: DEFAULT_MAX_CONCURRENT_UPLOADS,
            ignore_existing_files: false,
        }
    }
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct UploadItem {
    pub path: String,
    pub relative_path: String,
    pub timestamp: u64,
    pub retry_count: u32,
    pub waiting_for_lock: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct UploadProgress {
    pub total_queued: usize,
    pub total_uploaded: usize,
    pub total_failed: usize,
    pub in_flight: usize,
    pub current_uploading: Option<String>,
    /// Why uploads are not getting through, while the server cannot be
    /// reached or is turning requests away. Cleared by the next success.
    #[serde(default)]
    pub last_error: Option<String>,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct FileUploadStatus {
    pub relative_path: String,
    pub status: String,
    pub error: Option<String>,
}

/// Files waiting to be uploaded, oldest first, one entry per path. Filed by
/// path so that queueing a file does not walk the queue: the first scan of a
/// large folder queues every file in it.
pub type UploadQueue = Arc<Mutex<KeyedQueue<UploadItem>>>;

impl Keyed for UploadItem {
    fn key(&self) -> &str {
        &self.path
    }
}

/// Bumped, under the queue lock, each time the queue is cleared. A batch taken
/// before the clear (from an organization the device has since left) still goes
/// out with its old token, which the server refuses, and is not put back.
pub type UploadQueueGeneration = Arc<AtomicU64>;
pub type UploadConfigState = Arc<Mutex<UploadConfig>>;
pub type UploadProgressState = Arc<Mutex<UploadProgress>>;

#[derive(Clone, Serialize, Deserialize, Debug, Default)]
pub struct SessionContext {
    pub session_user_id: Option<String>,
    pub session_metadata: Option<HashMap<String, String>>,
    pub expires_at: Option<u64>, // Unix timestamp millis
}

impl SessionContext {
    /// Returns the active session fields if the session has not expired, or None values if expired.
    fn active_fields(&self) -> (Option<&String>, Option<&HashMap<String, String>>) {
        if let Some(expires_at) = self.expires_at {
            if now_millis() > expires_at {
                return (None, None);
            }
        }
        (self.session_user_id.as_ref(), self.session_metadata.as_ref())
    }
}

pub type SessionContextState = Arc<Mutex<SessionContext>>;

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct OrgMember {
    #[serde(alias = "userId")]
    pub user_id: String,
    #[serde(alias = "firstName")]
    pub first_name: Option<String>,
    #[serde(alias = "lastName")]
    pub last_name: Option<String>,
    pub email: String,
    #[serde(alias = "imageUrl")]
    pub image_url: Option<String>,
}

// ── API request/response types ──────────────────────────────────────────

#[derive(Clone, Serialize, Deserialize)]
struct FileCheckItem {
    #[serde(rename = "fileName")]
    file_name: String,
    #[serde(rename = "contentType")]
    content_type: String,
    #[serde(rename = "crc32c")]
    crc32c: Option<String>,
    #[serde(rename = "fileCreatedAt", skip_serializing_if = "Option::is_none")]
    file_created_at: Option<String>,
    #[serde(rename = "fileModifiedAt", skip_serializing_if = "Option::is_none")]
    file_modified_at: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct GetPresignedBatchBody {
    files: Vec<FileCheckItem>,
    #[serde(rename = "sessionUserId", skip_serializing_if = "Option::is_none")]
    session_user_id: Option<String>,
    #[serde(rename = "sessionMetadata", skip_serializing_if = "Option::is_none")]
    session_metadata: Option<HashMap<String, String>>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
struct FileCheckResult {
    file_name: String,
    crc32c: Option<String>,
    status: String,
    /// Empty for a file the server rejected.
    #[serde(default)]
    file_id: String,
    upload_url: Option<String>,
    /// Why the server rejected the file.
    #[serde(default)]
    error: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct GetPresignedBatchResponse {
    success: bool,
    message: String,
    files: Vec<FileCheckResult>,
}

/// A queued file along with what the server is told about it.
struct PreparedUpload {
    item: UploadItem,
    content_type: String,
    check: FileCheckItem,
    /// What the file looked like when `check` was made from it
    size: u64,
    modified_ns: u64,
}

enum PutFailure {
    /// The file is no longer the one that was hashed, so the upload URL made
    /// for that hash must not be used for it.
    FileChanged,
    /// Another program has the file locked.
    InUse,
    Failed(HttpFailure),
}

// ── Small helpers ───────────────────────────────────────────────────────

pub fn emit_file_upload_status<R: Runtime>(
    relative_path: &str,
    status: &str,
    error: Option<String>,
    app_handle: &AppHandle<R>,
) {
    record_upload_status(
        app_handle,
        FileUploadStatus {
            relative_path: relative_path.to_string(),
            status: status.to_string(),
            error,
        },
    );
}

#[tauri::command]
pub fn get_upload_status_backlog(
    log: tauri::State<'_, UploadStatusLog>,
) -> Result<Vec<FileUploadStatus>, String> {
    Ok(log.lock().iter().cloned().collect())
}

/// Whether a path relative to the watched folder matches an ignore pattern.
/// A pattern applies at any depth, so `.DS_Store` and `node_modules/**` also
/// match inside subfolders, and Windows separators match a `/` in a pattern.
pub fn should_ignore_file(relative_path: &str, ignored_patterns: &[String]) -> bool {
    let path = relative_path.replace('\\', "/");
    let patterns: Vec<glob::Pattern> = ignored_patterns
        .iter()
        .filter_map(|pattern| glob::Pattern::new(&pattern.replace('\\', "/")).ok())
        .collect();
    // The path itself, then the path below each of its folders
    let below_each_folder = path.match_indices('/').map(|(index, _)| &path[index + 1..]);
    std::iter::once(path.as_str())
        .chain(below_each_folder)
        .any(|candidate| patterns.iter().any(|pattern| pattern.matches(candidate)))
}

fn get_content_type(file_path: &str) -> String {
    mime_guess::from_path(file_path)
        .first_or_octet_stream()
        .to_string()
}

pub fn get_relative_path(absolute_path: &str, base_path: &str) -> String {
    // Try cheap string-based approach first (no filesystem I/O)
    if absolute_path.starts_with(base_path) {
        let relative = absolute_path
            .trim_start_matches(base_path)
            .trim_start_matches('/')
            .trim_start_matches('\\');
        if !relative.is_empty() {
            return relative.to_string();
        }
    }

    // Fall back to canonicalize only when string approach fails (e.g. symlinks)
    if let Ok(abs) = std::path::Path::new(absolute_path).canonicalize() {
        if let Ok(base) = std::path::Path::new(base_path).canonicalize() {
            if let Ok(relative) = abs.strip_prefix(&base) {
                return relative.to_string_lossy().to_string();
            }
        }
    }

    absolute_path.to_string()
}

fn encode_crc32c(hash: u32) -> String {
    general_purpose::STANDARD.encode(hash.to_be_bytes())
}

fn system_time_to_iso8601(time: SystemTime) -> Option<String> {
    let duration = time.duration_since(UNIX_EPOCH).ok()?;
    let datetime: DateTime<Utc> =
        DateTime::from_timestamp(duration.as_secs() as i64, duration.subsec_nanos())?;
    Some(datetime.to_rfc3339())
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn get_auth_token<R: Runtime>(app_handle: &AppHandle<R>) -> Result<Option<String>, String> {
    let store = app_handle
        .store(SETTINGS_STORE_FILENAME)
        .map_err(|e| format!("Failed to access store: {e}"))?;
    Ok(store
        .get("token")
        .and_then(|v| v.as_str().map(String::from)))
}

// ── Queue management ────────────────────────────────────────────────────

pub fn add_to_upload_queue_sync<R: Runtime>(
    file_path: String,
    base_path: String,
    upload_queue: &UploadQueue,
    upload_config: &UploadConfigState,
    app_handle: &AppHandle<R>,
) {
    add_to_upload_queue_with_event_type(
        file_path,
        base_path,
        upload_queue,
        upload_config,
        EVENT_TYPE_MODIFIED,
        app_handle,
    );
}

pub fn add_to_upload_queue_with_event_type<R: Runtime>(
    file_path: String,
    base_path: String,
    upload_queue: &UploadQueue,
    upload_config: &UploadConfigState,
    event_type: &str,
    app_handle: &AppHandle<R>,
) {
    let config = upload_config.lock().clone();
    let relative_path = get_relative_path(&file_path, &base_path);

    if !config.enabled {
        debug!("Upload is disabled, skipping file: {file_path}");
        emit_file_upload_status(&relative_path, STATUS_IGNORED, None, app_handle);
        return;
    }

    if config.ignore_existing_files && event_type == EVENT_TYPE_INITIAL {
        debug!("Ignoring existing file due to ignore_existing_files setting: {file_path}");
        emit_file_upload_status(&relative_path, STATUS_IGNORED, None, app_handle);
        return;
    }

    if should_ignore_file(&relative_path, &config.ignored_patterns) {
        debug!("File '{relative_path}' matches ignore pattern, skipping upload");
        emit_file_upload_status(&relative_path, STATUS_IGNORED, None, app_handle);
        return;
    }

    // Only queue actual files, not directories
    match std::fs::metadata(&file_path) {
        Ok(metadata) if metadata.is_file() => {
            let upload_item = UploadItem {
                path: file_path.clone(),
                relative_path: relative_path.clone(),
                timestamp: now_millis(),
                retry_count: 0,
                waiting_for_lock: false,
            };

            let mut queue = upload_queue.lock();
            let had_duplicate = queue.push_back(upload_item).is_some();

            if had_duplicate {
                debug!(
                    "Updated existing queue item for file: {} (queue size: {})",
                    relative_path,
                    queue.len()
                );
            } else {
                info!(
                    "Added file to upload queue: {} (queue size: {})",
                    relative_path,
                    queue.len()
                );
            }

            emit_file_upload_status(&relative_path, STATUS_QUEUED, None, app_handle);
        }
        Ok(metadata) if metadata.is_dir() => {
            debug!("Path '{relative_path}' is a directory, skipping upload");
            emit_file_upload_status(&relative_path, STATUS_DIRECTORY, None, app_handle);
        }
        Ok(_) => {
            debug!("Path '{relative_path}' is not a file, skipping upload");
            emit_file_upload_status(&relative_path, STATUS_IGNORED, None, app_handle);
        }
        Err(e) => {
            warn!("Failed to get metadata for file '{relative_path}': {e}");
        }
    }
}

// ── Hash cache ──────────────────────────────────────────────────────────

pub const HASH_CACHE_FILENAME: &str = "hash_cache.json";
const HASH_CACHE_SAVE_INTERVAL: Duration = Duration::from_secs(10);
/// The cache is emptied past this many files rather than grow without bound
/// as watched folders come and go; the next pass over each file refills it.
const MAX_HASH_CACHE_ENTRIES: usize = 500_000;
const HASH_READ_BUFFER_BYTES: usize = 1024 * 1024;

#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
struct CachedHash {
    size: u64,
    modified_ns: u64,
    crc32c: String,
}

/// The CRC32C of each file as it was last read, keyed by absolute path. A file
/// whose size and modified time are unchanged is not read again, so a restart
/// does not re-read the whole watched folder. The server still decides whether
/// each file needs uploading; the cache only spares the read.
#[derive(Default)]
struct HashCache {
    entries: HashMap<String, CachedHash>,
    path: Option<std::path::PathBuf>,
    dirty: bool,
    last_saved: Option<std::time::Instant>,
}

impl HashCache {
    fn load(path: Option<std::path::PathBuf>) -> Self {
        let entries = path
            .as_ref()
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            entries,
            path,
            dirty: false,
            last_saved: None,
        }
    }

    fn get(&self, path: &str, size: u64, modified_ns: u64) -> Option<String> {
        self.entries
            .get(path)
            .filter(|cached| cached.size == size && cached.modified_ns == modified_ns)
            .map(|cached| cached.crc32c.clone())
    }

    fn insert(&mut self, path: String, cached: CachedHash) {
        if self.entries.len() >= MAX_HASH_CACHE_ENTRIES {
            self.entries.clear();
        }
        self.entries.insert(path, cached);
        self.dirty = true;
    }

    /// The serialized cache and where to write it, when there are unsaved
    /// changes and the last save was not too recent.
    fn take_due_save(&mut self) -> Option<(std::path::PathBuf, Vec<u8>)> {
        let recently_saved = self
            .last_saved
            .is_some_and(|saved| saved.elapsed() < HASH_CACHE_SAVE_INTERVAL);
        if !self.dirty || recently_saved {
            return None;
        }
        let path = self.path.clone()?;
        let bytes = serde_json::to_vec(&self.entries).ok()?;
        self.dirty = false;
        self.last_saved = Some(std::time::Instant::now());
        Some((path, bytes))
    }
}

type HashCacheState = Arc<Mutex<HashCache>>;

async fn save_hash_cache_if_due(cache: &HashCacheState) {
    let Some((path, bytes)) = cache.lock().take_due_save() else {
        return;
    };
    let result = tokio::task::spawn_blocking(move || {
        // Written beside the cache and renamed over it, so a crash mid-write
        // leaves the previous cache rather than a truncated one.
        let temporary = path.with_extension("json.tmp");
        std::fs::write(&temporary, bytes)?;
        std::fs::rename(&temporary, &path)
    })
    .await;
    if let Ok(Err(e)) = result {
        warn!("Failed to save the file hash cache: {e}");
    }
}

fn hash_file(path: &str) -> std::io::Result<String> {
    use std::io::Read;

    let mut file = std::fs::File::open(path)?;
    let mut buffer = vec![0u8; HASH_READ_BUFFER_BYTES];
    let mut hash = 0u32;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hash = crc32c::crc32c_append(hash, &buffer[..read]);
    }
    Ok(encode_crc32c(hash))
}

fn modified_ns(metadata: &std::fs::Metadata) -> u64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |elapsed| elapsed.as_nanos() as u64)
}

// ── Preparing a batch ───────────────────────────────────────────────────

const MAX_CONCURRENT_HASHES: usize = 8;

enum Prepared {
    Ready(PreparedUpload),
    /// The file was deleted or replaced by a folder before it could be read.
    Gone,
    /// The file is there but could not be read.
    Unreadable(UploadItem, String),
    /// Another program still has the file locked.
    InUse(UploadItem),
}

/// Windows reports a file that another program has locked as
/// `ERROR_SHARING_VIOLATION` (32) or `ERROR_LOCK_VIOLATION` (33).
fn is_in_use(error: &std::io::Error) -> bool {
    cfg!(windows) && matches!(error.raw_os_error(), Some(32 | 33))
}

fn unreadable(item: UploadItem, error: std::io::Error) -> Prepared {
    if is_in_use(&error) {
        Prepared::InUse(item)
    } else {
        Prepared::Unreadable(item, format!("Could not read the file: {error}"))
    }
}

/// Reads what the server needs to know about one queued file. The content is
/// hashed in pieces and never held in memory whole.
async fn prepare_item(item: UploadItem, cache: &HashCacheState) -> Prepared {
    let metadata = match tokio::fs::metadata(&item.path).await {
        Ok(metadata) if metadata.is_file() => metadata,
        Ok(_) => return Prepared::Gone,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Prepared::Gone,
        Err(e) => return unreadable(item, e),
    };
    let size = metadata.len();
    let modified = modified_ns(&metadata);

    let cached = cache.lock().get(&item.path, size, modified);
    let crc32c = match cached {
        Some(crc32c) => {
            debug!(
                "'{}' is unchanged since it was last read; not reading it again",
                item.relative_path
            );
            crc32c
        }
        None => {
            let path = item.path.clone();
            let hashed = tokio::task::spawn_blocking(move || hash_file(&path)).await;
            let crc32c = match hashed {
                Ok(Ok(crc32c)) => crc32c,
                Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => return Prepared::Gone,
                Ok(Err(e)) => return unreadable(item, e),
                Err(e) => {
                    return Prepared::Unreadable(item, format!("Could not read the file: {e}"))
                }
            };
            // A file written to while it was being read has a hash of neither
            // its old nor its new content.
            match tokio::fs::metadata(&item.path).await {
                Ok(after) if after.len() == size && modified_ns(&after) == modified => {}
                _ => {
                    return Prepared::Unreadable(
                        item,
                        "The file changed while it was being read".to_string(),
                    )
                }
            }
            cache.lock().insert(
                item.path.clone(),
                CachedHash {
                    size,
                    modified_ns: modified,
                    crc32c: crc32c.clone(),
                },
            );
            crc32c
        }
    };

    let content_type = get_content_type(&item.path);
    let check = FileCheckItem {
        file_name: item.relative_path.clone(),
        content_type: content_type.clone(),
        crc32c: Some(crc32c),
        file_created_at: metadata.created().ok().and_then(system_time_to_iso8601),
        file_modified_at: metadata.modified().ok().and_then(system_time_to_iso8601),
    };
    Prepared::Ready(PreparedUpload {
        item,
        content_type,
        check,
        size,
        modified_ns: modified,
    })
}

async fn prepare_batch_items(items: Vec<UploadItem>, cache: &HashCacheState) -> Vec<Prepared> {
    stream::iter(items)
        .map(|item| prepare_item(item, cache))
        .buffered(MAX_CONCURRENT_HASHES)
        .collect()
        .await
}

// ── Batch presigned URL request ─────────────────────────────────────────

/// The delays and time limits of the upload loop, and where it keeps its hash
/// cache. The app always runs with the defaults; tests shorten them.
#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct UploadOptions {
    /// No cache is read or written without a path.
    pub hash_cache_path: Option<std::path::PathBuf>,
    /// Wait before a failed request for upload URLs is sent again, and the
    /// unit a failed file's own wait grows from.
    pub retry_delay: Duration,
    /// The server signs one URL per file, so a full batch takes a while.
    pub upload_urls_timeout: Duration,
    /// Time allowed for an upload before the allowance for its size.
    pub upload_base_timeout: Duration,
    /// The server reads the stored object back before answering.
    pub confirm_timeout: Duration,
    pub confirm_retry_delay: Duration,
    /// Upload URLs last 15 minutes on the server. A file still waiting for an
    /// upload slot this long after its URL was issued asks for a fresh one.
    pub upload_url_max_age: Duration,
}

impl Default for UploadOptions {
    fn default() -> Self {
        Self {
            hash_cache_path: None,
            retry_delay: RETRY_DELAY,
            upload_urls_timeout: Duration::from_secs(120),
            upload_base_timeout: Duration::from_secs(120),
            confirm_timeout: Duration::from_secs(60),
            confirm_retry_delay: Duration::from_secs(2),
            upload_url_max_age: Duration::from_secs(10 * 60),
        }
    }
}

async fn get_presigned_urls_batch<R: Runtime>(
    prepared: &[PreparedUpload],
    config: &UploadConfig,
    session_context: &SessionContext,
    token: &str,
    client: &SharedHttpClient,
    app_handle: &AppHandle<R>,
    timeout: Duration,
) -> Result<Vec<FileCheckResult>, HttpFailure> {
    info!(
        "Requesting presigned URLs for {} files in batch",
        prepared.len()
    );

    let batch_url = format!("{}/api/sync/upload-urls", config.server_url);
    let (active_user_id, active_metadata) = session_context.active_fields();
    let response = client
        .post(&batch_url)
        .header("Authorization", format!("Bearer {token}"))
        .json(&GetPresignedBatchBody {
            files: prepared.iter().map(|upload| upload.check.clone()).collect(),
            session_user_id: active_user_id.cloned(),
            session_metadata: active_metadata.cloned(),
        })
        .timeout(timeout)
        .send()
        .await
        .map_err(|e| {
            HttpFailure::transport(format!("Failed to send batch presigned request: {e}"))
        })?;

    let response =
        check_sync_failure(response, "Batch presigned request", token, app_handle).await?;

    let batch_response: GetPresignedBatchResponse = response.json().await.map_err(|e| {
        HttpFailure::transport(format!("Failed to parse batch presigned response: {e}"))
    })?;

    info!(
        "Batch request successful: {} files processed",
        batch_response.files.len()
    );

    Ok(batch_response.files)
}

// ── Single file upload ──────────────────────────────────────────────────

/// An upload slower than this on average is taken to have stalled.
const MIN_UPLOAD_BYTES_PER_SEC: u64 = 25_000;

fn upload_timeout(base: Duration, size: u64) -> Duration {
    base + Duration::from_secs(size / MIN_UPLOAD_BYTES_PER_SEC)
}

/// PUT the file to the presigned URL, streamed from disk so a large file is
/// never held in memory. This is the only part that should be held under the
/// concurrency semaphore.
async fn upload_file_put(
    upload: &PreparedUpload,
    upload_url: &str,
    client: &SharedHttpClient,
    base_timeout: Duration,
) -> Result<(), PutFailure> {
    let item = &upload.item;
    info!(
        "Starting upload for file: {} (attempt: {})",
        item.relative_path,
        item.retry_count + 1
    );

    let unreadable = |e: std::io::Error| {
        if is_in_use(&e) {
            return PutFailure::InUse;
        }
        PutFailure::Failed(HttpFailure::transport(format!(
            "Could not read '{}' to upload it: {e}",
            item.relative_path
        )))
    };
    let file = tokio::fs::File::open(&item.path).await.map_err(unreadable)?;
    // Checked on the open file, so what is streamed is what was checked
    let metadata = file.metadata().await.map_err(unreadable)?;
    let size = metadata.len();
    if size != upload.size || modified_ns(&metadata) != upload.modified_ns {
        return Err(PutFailure::FileChanged);
    }

    let response = client
        .put(upload_url)
        .header(reqwest::header::CONTENT_TYPE, &upload.content_type)
        // A streamed body has no length of its own; without this header it
        // would be sent chunked.
        .header(reqwest::header::CONTENT_LENGTH, size)
        .timeout(upload_timeout(base_timeout, size))
        .body(reqwest::Body::from(file))
        .send()
        .await
        .map_err(|e| {
            PutFailure::Failed(HttpFailure::transport(format!(
                "Failed to upload file '{}' to presigned URL: {e}",
                item.relative_path
            )))
        })?;

    check_response(response, &format!("Upload for '{}'", item.relative_path))
        .await
        .map_err(PutFailure::Failed)?;

    info!(
        "Successfully uploaded file: {} ({size} bytes)",
        item.relative_path
    );

    Ok(())
}

const CONFIRM_ATTEMPTS: u32 = 3;

/// Tells the server the object is stored. Until this succeeds the server does
/// not count the file as uploaded, so a failure here is a failed upload. The
/// call is safe to repeat, so a failure that can clear up is tried again before
/// the whole file is sent again.
async fn confirm_upload<R: Runtime>(
    file_id: &str,
    config: &UploadConfig,
    token: &str,
    client: &SharedHttpClient,
    app_handle: &AppHandle<R>,
    options: &UploadOptions,
) -> Result<(), HttpFailure> {
    let confirm_url = format!("{}/api/sync/{}/confirm-upload", config.server_url, file_id);
    let mut attempt = 1;
    loop {
        let result = match client
            .post(&confirm_url)
            .header("Authorization", format!("Bearer {token}"))
            .timeout(options.confirm_timeout)
            .send()
            .await
        {
            Ok(response) => check_sync_failure(
                response,
                &format!("Confirming the upload of file ID '{file_id}'"),
                token,
                app_handle,
            )
            .await
            .map(|_| ()),
            Err(e) => Err(HttpFailure::transport(format!(
                "Failed to confirm the upload of file ID '{file_id}': {e}"
            ))),
        };
        match result {
            Err(failure) if !failure.is_refusal() && attempt < CONFIRM_ATTEMPTS => {
                warn!("{} (attempt {attempt}/{CONFIRM_ATTEMPTS})", failure.message);
                sleep(options.confirm_retry_delay * attempt).await;
                attempt += 1;
            }
            result => return result,
        }
    }
}

// ── Background queue processor ──────────────────────────────────────────

fn is_ready(item: &UploadItem, now_ms: u64, delay_ms: u64) -> bool {
    item.timestamp.saturating_add(delay_ms) <= now_ms
}

/// Take up to `limit` items that have aged past the upload delay, oldest
/// first. An item waiting out a retry delay does not hold back the items
/// behind it.
fn collect_ready_items(
    queue: &mut KeyedQueue<UploadItem>,
    delay_ms: u64,
    limit: usize,
) -> Vec<UploadItem> {
    let now_ms = now_millis();
    let ready = queue.take_where(limit, |item| is_ready(item, now_ms, delay_ms));

    if !ready.is_empty() {
        debug!(
            "Collected {} ready files for batch processing (queue remaining: {})",
            ready.len(),
            queue.len()
        );
    }

    ready
}

struct Batch {
    generation: u64,
    token: String,
    items: Vec<UploadItem>,
}

/// Takes the next ready batch along with the token it must be sent with.
/// Takes nothing while there is no token, so uploads pause until the device is
/// paired again and the queue is kept.
fn take_batch(
    queue: &UploadQueue,
    generation: &UploadQueueGeneration,
    token: Option<String>,
    delay_ms: u64,
    limit: usize,
) -> Option<Batch> {
    let token = token?;
    let mut queue = queue.lock();
    let items = collect_ready_items(&mut queue, delay_ms, limit);
    (!items.is_empty()).then(|| Batch {
        generation: generation.load(Ordering::SeqCst),
        token,
        items,
    })
}

/// Puts items back on the queue, unless it was cleared after their batch was
/// taken. A file that changed and was queued again in the meantime keeps that
/// newer entry, so it is not uploaded twice.
fn requeue(
    queue: &UploadQueue,
    generation: &UploadQueueGeneration,
    batch_generation: u64,
    items: impl IntoIterator<Item = UploadItem>,
) {
    let mut queue = queue.lock();
    if generation.load(Ordering::SeqCst) == batch_generation {
        for item in items {
            queue.push_back_if_absent(item);
        }
    }
}

fn clear_queue(queue: &UploadQueue, generation: &UploadQueueGeneration) {
    let mut queue = queue.lock();
    generation.fetch_add(1, Ordering::SeqCst);
    queue.clear();
}

/// How long a file waits before its next try, on top of the upload delay.
fn retry_backoff(retry_delay: Duration, retry_count: u32) -> Duration {
    retry_delay * 2u32.saturating_pow(retry_count)
}

/// Where each file taken off the queue ends up. Every file leaves through
/// exactly one of these, which is what keeps the in-flight count true.
struct UploadTracker<R: Runtime> {
    queue: UploadQueue,
    generation: UploadQueueGeneration,
    progress: UploadProgressState,
    app_handle: AppHandle<R>,
    retry_delay: Duration,
}

impl<R: Runtime> Clone for UploadTracker<R> {
    fn clone(&self) -> Self {
        Self {
            queue: self.queue.clone(),
            generation: self.generation.clone(),
            progress: self.progress.clone(),
            app_handle: self.app_handle.clone(),
            retry_delay: self.retry_delay,
        }
    }
}

impl<R: Runtime> UploadTracker<R> {
    fn update(&self, change: impl FnOnce(&mut UploadProgress)) {
        let mut progress = self.progress.lock();
        change(&mut progress);
        progress.total_queued = self.queue.lock().len();
        record_upload_progress(&self.app_handle, &progress);
    }

    fn taken(&self, count: usize) {
        self.update(|progress| progress.in_flight += count);
    }

    /// The files are no longer in flight and are counted nowhere else: they
    /// went back on the queue or no longer exist.
    fn released(&self, count: usize) {
        self.update(|progress| progress.in_flight = progress.in_flight.saturating_sub(count));
    }

    fn uploaded(&self, item: &UploadItem) {
        emit_file_upload_status(&item.relative_path, STATUS_UPLOADED, None, &self.app_handle);
        self.update(|progress| {
            progress.total_uploaded += 1;
            progress.in_flight = progress.in_flight.saturating_sub(1);
        });
    }

    /// The file will not be tried again until it changes or the folder is
    /// scanned again.
    fn failed(&self, item: &UploadItem, error: String) {
        error!("Upload failed for '{}': {error}", item.relative_path);
        let _ = self
            .app_handle
            .emit("upload_failed", (&item.relative_path, error.clone()));
        emit_file_upload_status(
            &item.relative_path,
            STATUS_FAILED,
            Some(error),
            &self.app_handle,
        );
        self.update(|progress| {
            progress.total_failed += 1;
            progress.in_flight = progress.in_flight.saturating_sub(1);
        });
    }

    fn back_on_queue(&self, mut item: UploadItem, wait: Duration, batch_generation: u64) {
        item.timestamp = now_millis() + wait.as_millis() as u64;
        emit_file_upload_status(&item.relative_path, STATUS_QUEUED, None, &self.app_handle);
        requeue(&self.queue, &self.generation, batch_generation, [item]);
        self.released(1);
    }

    /// The file changed after it was hashed, so it starts again from the top.
    fn changed(&self, item: UploadItem, batch_generation: u64) {
        self.back_on_queue(item, Duration::ZERO, batch_generation);
    }

    /// Nothing reports a lock being released, so the file is tried again
    /// until it can be read or its folder is no longer watched. Waiting is
    /// not a failed attempt.
    fn in_use(&self, mut item: UploadItem, batch_generation: u64) {
        let watched = self.app_handle.state::<WatchedFolderState>().lock().clone();
        if !watched.is_some_and(|folder| std::path::Path::new(&item.path).starts_with(folder)) {
            info!(
                "'{}' is locked and its folder is no longer watched; not waiting for it",
                item.relative_path
            );
            self.released(1);
            return;
        }
        if !item.waiting_for_lock {
            info!(
                "'{}' is locked by another program; waiting for it",
                item.relative_path
            );
            item.waiting_for_lock = true;
        }
        self.back_on_queue(item, self.retry_delay, batch_generation);
    }

    /// Puts the file back for another try after a delay, or gives up on it
    /// once it has used its tries.
    fn retry_or_fail(&self, mut item: UploadItem, error: String, batch_generation: u64) {
        item.retry_count += 1;
        if item.retry_count >= MAX_RETRY_COUNT {
            self.failed(&item, error);
            return;
        }
        warn!(
            "Upload of '{}' failed (attempt {}/{}), will retry: {error}",
            item.relative_path, item.retry_count, MAX_RETRY_COUNT
        );
        let wait = retry_backoff(self.retry_delay, item.retry_count);
        self.back_on_queue(item, wait, batch_generation);
    }

    /// Shows or clears the reason uploads are not getting through.
    fn set_error(&self, error: Option<String>) {
        if self.progress.lock().last_error != error {
            self.update(|progress| progress.last_error = error);
        }
    }
}

/// The server answers in request order; the name search covers a server that
/// does not.
fn result_for<'a>(
    results: &'a [FileCheckResult],
    index: usize,
    relative_path: &str,
) -> Option<&'a FileCheckResult> {
    results
        .get(index)
        .filter(|result| result.file_name == relative_path)
        .or_else(|| {
            results
                .iter()
                .find(|result| result.file_name == relative_path)
        })
}

/// What to do after the server failed a request for upload URLs.
#[derive(Debug, PartialEq)]
enum BatchFailure {
    /// The failure is not about these files (no network, a server error, the
    /// session user or instrument is missing): keep them and try again later.
    TryAgainLater,
    /// The server refused the request and it held several files: try fewer at
    /// a time to find the ones it refuses.
    TrySmallerBatch(usize),
    /// The server refused a request holding only this file.
    FileRefused,
}

/// The server's 400 when the session user matches more than one account. It
/// is about the session, not the files, and comes back for every file sent.
const AMBIGUOUS_SESSION_USER_MESSAGE: &str = "Multiple users found";

fn classify_batch_failure(failure: &HttpFailure, batch_size: usize) -> BatchFailure {
    if !failure.is_refusal() || failure.message.contains(AMBIGUOUS_SESSION_USER_MESSAGE) {
        BatchFailure::TryAgainLater
    } else if batch_size > 1 {
        BatchFailure::TrySmallerBatch(batch_size / 2)
    } else {
        BatchFailure::FileRefused
    }
}

const MAX_TRANSIENT_DELAY: Duration = Duration::from_secs(60);

#[allow(clippy::too_many_arguments)]
pub async fn process_upload_queue<R: Runtime>(
    upload_queue: UploadQueue,
    queue_generation: UploadQueueGeneration,
    upload_config: UploadConfigState,
    upload_progress: UploadProgressState,
    session_context_state: SessionContextState,
    http_client: SharedHttpClient,
    app_handle: AppHandle<R>,
    options: UploadOptions,
) {
    let mut semaphore = Arc::new(Semaphore::new(DEFAULT_MAX_CONCURRENT_UPLOADS));
    let mut last_max_concurrent = DEFAULT_MAX_CONCURRENT_UPLOADS;
    let mut batch_limit = MAX_BATCH_SIZE;
    let mut transient_delay = options.retry_delay;

    let hash_cache: HashCacheState = Arc::new(Mutex::new(HashCache::load(
        options.hash_cache_path.clone(),
    )));
    let tracker = UploadTracker {
        queue: upload_queue.clone(),
        generation: queue_generation.clone(),
        progress: upload_progress,
        app_handle: app_handle.clone(),
        retry_delay: options.retry_delay,
    };

    loop {
        save_hash_cache_if_due(&hash_cache).await;

        let config = upload_config.lock().clone();

        if !config.enabled {
            sleep(DISABLED_CHECK_INTERVAL).await;
            continue;
        }

        // Recreate semaphore if concurrency setting changed
        if config.max_concurrent_uploads != last_max_concurrent {
            semaphore = Arc::new(Semaphore::new(config.max_concurrent_uploads.max(1)));
            last_max_concurrent = config.max_concurrent_uploads;
        }

        // An expired token is treated like a missing one: the queue is kept
        // until the device is paired again.
        let token = get_auth_token(&app_handle)
            .ok()
            .flatten()
            .filter(|token| !is_expired(token, now_millis() / 1000));
        let Some(batch) = take_batch(
            &upload_queue,
            &queue_generation,
            token,
            config.upload_delay_ms,
            batch_limit,
        ) else {
            sleep(QUEUE_POLL_INTERVAL).await;
            continue;
        };
        tracker.taken(batch.items.len());

        let mut ready = Vec::new();
        for prepared in prepare_batch_items(batch.items, &hash_cache).await {
            match prepared {
                Prepared::Ready(upload) => ready.push(upload),
                Prepared::Gone => tracker.released(1),
                Prepared::Unreadable(item, error) => {
                    tracker.retry_or_fail(item, error, batch.generation)
                }
                Prepared::InUse(item) => tracker.in_use(item, batch.generation),
            }
        }
        if ready.is_empty() {
            continue;
        }

        // Get presigned URLs for the batch (read session context at request time)
        let session_context = session_context_state.lock().clone();
        let results = match get_presigned_urls_batch(
            &ready,
            &config,
            &session_context,
            &batch.token,
            &http_client,
            &app_handle,
            options.upload_urls_timeout,
        )
        .await
        {
            Ok(results) => {
                batch_limit = (batch_limit * 2).min(MAX_BATCH_SIZE);
                transient_delay = options.retry_delay;
                tracker.set_error(None);
                results
            }
            Err(failure) => {
                error!("{}", failure.message);
                let size = ready.len();
                match classify_batch_failure(&failure, size) {
                    BatchFailure::FileRefused => {
                        tracker.failed(&ready[0].item, failure.message);
                        sleep(BATCH_PROCESSING_DELAY).await;
                    }
                    BatchFailure::TrySmallerBatch(limit) => {
                        batch_limit = limit;
                        requeue(
                            &upload_queue,
                            &queue_generation,
                            batch.generation,
                            ready.into_iter().map(|upload| upload.item),
                        );
                        tracker.released(size);
                        sleep(BATCH_PROCESSING_DELAY).await;
                    }
                    BatchFailure::TryAgainLater => {
                        requeue(
                            &upload_queue,
                            &queue_generation,
                            batch.generation,
                            ready.into_iter().map(|upload| upload.item),
                        );
                        tracker.released(size);
                        tracker.set_error(Some(failure.message));
                        sleep(transient_delay).await;
                        transient_delay = (transient_delay * 2).min(MAX_TRANSIENT_DELAY);
                    }
                }
                continue;
            }
        };
        let urls_issued = std::time::Instant::now();

        for (index, upload) in ready.into_iter().enumerate() {
            let Some(result) = result_for(&results, index, &upload.item.relative_path) else {
                tracker.retry_or_fail(
                    upload.item,
                    "The server returned no result for this file".to_string(),
                    batch.generation,
                );
                continue;
            };

            let upload_url = match (result.status.as_str(), &result.upload_url) {
                (STATUS_EXISTS, _) => {
                    info!(
                        "File '{}' already exists (file_id: {}), skipping upload",
                        upload.item.relative_path, result.file_id
                    );
                    tracker.uploaded(&upload.item);
                    continue;
                }
                (STATUS_NEEDS_UPLOAD, Some(url)) => url.clone(),
                (STATUS_NEEDS_UPLOAD, None) => {
                    tracker.retry_or_fail(
                        upload.item,
                        "The server asked for this file but gave no upload URL".to_string(),
                        batch.generation,
                    );
                    continue;
                }
                (status, _) => {
                    let error = result.error.clone().unwrap_or_else(|| {
                        format!("The server did not accept this file (status: {status})")
                    });
                    tracker.failed(&upload.item, error);
                    continue;
                }
            };

            // Spawn concurrent upload task (item is already tracked as in-flight)
            let permit = semaphore.clone().acquire_owned().await.unwrap();
            if urls_issued.elapsed() > options.upload_url_max_age {
                // Not a failed try: the file only waited too long for a slot.
                requeue(
                    &upload_queue,
                    &queue_generation,
                    batch.generation,
                    [upload.item],
                );
                tracker.released(1);
                continue;
            }

            let tracker = tracker.clone();
            let config = config.clone();
            let client = http_client.clone();
            let batch_generation = batch.generation;
            let token = batch.token.clone();
            let file_id = result.file_id.clone();
            let options = options.clone();

            tauri::async_runtime::spawn(async move {
                emit_file_upload_status(
                    &upload.item.relative_path,
                    STATUS_UPLOADING,
                    None,
                    &tracker.app_handle,
                );
                let put =
                    upload_file_put(&upload, &upload_url, &client, options.upload_base_timeout)
                        .await;

                // Release the permit immediately after PUT so the next upload can start
                drop(permit);

                let outcome = match put {
                    Ok(()) => {
                        confirm_upload(
                            &file_id,
                            &config,
                            &token,
                            &client,
                            &tracker.app_handle,
                            &options,
                        )
                        .await
                    }
                    Err(PutFailure::FileChanged) => {
                        // Not a failed attempt: the file goes round again to
                        // be hashed and asked about as it is now.
                        info!(
                            "'{}' changed while waiting to upload; checking it again",
                            upload.item.relative_path
                        );
                        tracker.changed(upload.item, batch_generation);
                        return;
                    }
                    Err(PutFailure::InUse) => {
                        tracker.in_use(upload.item, batch_generation);
                        return;
                    }
                    Err(PutFailure::Failed(failure)) => Err(HttpFailure {
                        // A refused PUT is usually an expired URL, which a
                        // fresh one fixes, so it is always worth another try.
                        status: None,
                        ..failure
                    }),
                };
                match outcome {
                    Ok(()) => {
                        debug!(
                            "Upload completed for: {} (file_id: {file_id})",
                            upload.item.relative_path
                        );
                        tracker.uploaded(&upload.item);
                    }
                    Err(failure) if failure.is_refusal() => {
                        tracker.failed(&upload.item, failure.message)
                    }
                    Err(failure) => {
                        tracker.retry_or_fail(upload.item, failure.message, batch_generation)
                    }
                }
            });
        }

        sleep(BATCH_PROCESSING_DELAY).await;
    }
}

// ── Tauri commands ──────────────────────────────────────────────────────

#[tauri::command]
pub fn get_upload_config(
    upload_config: tauri::State<'_, UploadConfigState>,
) -> Result<UploadConfig, String> {
    Ok(upload_config.lock().clone())
}

#[tauri::command]
pub fn set_upload_config(
    config: UploadConfig,
    upload_config: tauri::State<'_, UploadConfigState>,
    app_handle: AppHandle,
) -> Result<String, String> {
    *upload_config.lock() = config.clone();

    if let Ok(store) = app_handle.store(SETTINGS_STORE_FILENAME) {
        match serde_json::to_value(&config) {
            Ok(value) => store.set(UPLOAD_CONFIG_STORE_KEY, value),
            Err(e) => log::error!("Failed to serialize upload config for persistence: {e}"),
        }
    }

    Ok("Upload configuration updated".to_string())
}

const UPLOAD_CONFIG_STORE_KEY: &str = "upload_config";

/// Restore the upload config from the Tauri Store on startup. The server URL
/// always comes from the build environment, not the store, so a config saved
/// by a dev build can never point a production build at localhost.
pub fn restore_upload_config(app_handle: &AppHandle) -> Option<UploadConfig> {
    let store = app_handle.store(SETTINGS_STORE_FILENAME).ok()?;
    let value = store.get(UPLOAD_CONFIG_STORE_KEY)?;
    let mut config: UploadConfig = match serde_json::from_value(value.clone()) {
        Ok(config) => config,
        Err(e) => {
            log::warn!("Failed to restore upload config, using defaults: {e}");
            return None;
        }
    };
    config.server_url = UploadConfig::default().server_url;
    Some(config)
}

#[tauri::command]
pub fn get_upload_progress(
    upload_progress: tauri::State<'_, UploadProgressState>,
) -> Result<UploadProgress, String> {
    Ok(upload_progress.lock().clone())
}

#[tauri::command]
pub fn clear_upload_queue(
    upload_queue: tauri::State<'_, UploadQueue>,
    queue_generation: tauri::State<'_, UploadQueueGeneration>,
) -> Result<String, String> {
    clear_queue(&upload_queue, &queue_generation);
    Ok("Upload queue cleared".to_string())
}

#[tauri::command]
pub fn get_queue_size(upload_queue: tauri::State<'_, UploadQueue>) -> Result<usize, String> {
    Ok(upload_queue.lock().len())
}

#[tauri::command]
pub async fn trigger_manual_upload(
    file_path: String,
    base_path: String,
    upload_queue: tauri::State<'_, UploadQueue>,
    upload_config: tauri::State<'_, UploadConfigState>,
    app_handle: AppHandle,
) -> Result<String, String> {
    add_to_upload_queue_sync(
        file_path.clone(),
        base_path,
        upload_queue.inner(),
        upload_config.inner(),
        &app_handle,
    );
    Ok(format!("File queued for upload: {file_path}"))
}

// ── Session context commands ───────────────────────────────────────────

const SESSION_CONTEXT_STORE_KEY: &str = "session_context";

#[tauri::command]
pub fn get_session_context(
    session_context: tauri::State<'_, SessionContextState>,
) -> Result<SessionContext, String> {
    Ok(session_context.lock().clone())
}

#[tauri::command]
pub fn set_session_context(
    context: SessionContext,
    session_context: tauri::State<'_, SessionContextState>,
    app_handle: AppHandle,
) -> Result<String, String> {
    *session_context.lock() = context.clone();

    // Persist to store
    if let Ok(store) = app_handle.store(SETTINGS_STORE_FILENAME) {
        store.set(
            SESSION_CONTEXT_STORE_KEY,
            serde_json::to_value(&context).unwrap_or_default(),
        );
    }

    let _ = app_handle.emit("session_context_changed", &context);

    Ok("Session context updated".to_string())
}

#[tauri::command]
pub fn clear_session_context(
    session_context: tauri::State<'_, SessionContextState>,
    app_handle: AppHandle,
) -> Result<String, String> {
    let cleared = SessionContext::default();
    *session_context.lock() = cleared.clone();

    // Clear from store
    if let Ok(store) = app_handle.store(SETTINGS_STORE_FILENAME) {
        let _ = store.delete(SESSION_CONTEXT_STORE_KEY);
    }

    let _ = app_handle.emit("session_context_changed", &cleared);

    Ok("Session context cleared".to_string())
}

/// Restore session context from the Tauri Store on startup, clearing it if expired.
pub fn restore_session_context(app_handle: &AppHandle) -> SessionContext {
    let store = match app_handle.store(SETTINGS_STORE_FILENAME) {
        Ok(s) => s,
        Err(_) => return SessionContext::default(),
    };

    let ctx: SessionContext = match store.get(SESSION_CONTEXT_STORE_KEY) {
        Some(value) => match serde_json::from_value(value.clone()) {
            Ok(ctx) => ctx,
            Err(_) => return SessionContext::default(),
        },
        None => return SessionContext::default(),
    };

    // If expired, clear from store and return default
    if let Some(expires_at) = ctx.expires_at {
        if now_millis() > expires_at {
            let _ = store.delete(SESSION_CONTEXT_STORE_KEY);
            return SessionContext::default();
        }
    }

    ctx
}

// ── Org members command ────────────────────────────────────────────────

#[derive(Serialize, Deserialize)]
struct OrgMembersResponse {
    success: bool,
    members: Vec<OrgMember>,
}

#[tauri::command]
pub async fn get_org_members(
    search: Option<String>,
    upload_config: tauri::State<'_, UploadConfigState>,
    http_client: tauri::State<'_, SharedHttpClient>,
    app_handle: AppHandle,
) -> Result<Vec<OrgMember>, String> {
    let config = upload_config.lock().clone();
    let token = get_auth_token(&app_handle)?
        .ok_or_else(|| "Not authenticated".to_string())?;
    let url = format!("{}/api/sync/org-members", config.server_url);

    let mut request = http_client.get(&url);
    if let Some(ref q) = search {
        if !q.is_empty() {
            request = request.query(&[("search", q.as_str())]);
        }
    }
    request = request
        .header("Authorization", format!("Bearer {token}"))
        .timeout(API_TIMEOUT);

    let response = request
        .send()
        .await
        .map_err(|e| format!("Failed to fetch org members: {e}"))?;

    let response =
        check_sync_response(response, "Get org members", &token, &app_handle).await?;

    let body: OrgMembersResponse = response
        .json()
        .await
        .map_err(|e| format!("Failed to parse org members response: {e}"))?;

    Ok(body.members)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue_of(paths: &[&str]) -> UploadQueue {
        Arc::new(Mutex::new(
            paths
                .iter()
                .map(|path| UploadItem {
                    path: path.to_string(),
                    relative_path: path.to_string(),
                    timestamp: 0,
                    retry_count: 0,
                    waiting_for_lock: false,
                })
                .collect(),
        ))
    }

    fn paths(queue: &UploadQueue) -> Vec<String> {
        queue.lock().iter().map(|item| item.path.clone()).collect()
    }

    #[test]
    fn nothing_is_taken_while_there_is_no_token() {
        let queue = queue_of(&["a", "b"]);
        let generation = UploadQueueGeneration::default();

        assert!(take_batch(&queue, &generation, None, 0, MAX_BATCH_SIZE).is_none());
        assert_eq!(paths(&queue), ["a", "b"]);
    }

    // The batch's request fails after signIn cleared the queue; putting it
    // back would send it with the new organization's token on the next pass.
    #[test]
    fn a_failed_batch_is_not_put_back_after_the_queue_is_cleared() {
        let queue = queue_of(&["a", "b"]);
        let generation = UploadQueueGeneration::default();
        let batch = take_batch(&queue, &generation, Some("old".to_string()), 0, MAX_BATCH_SIZE).unwrap();

        clear_queue(&queue, &generation);
        requeue(&queue, &generation, batch.generation, batch.items);

        assert!(paths(&queue).is_empty());
    }

    #[test]
    fn a_failed_batch_is_put_back_while_the_queue_is_unchanged() {
        let queue = queue_of(&["a", "b"]);
        let generation = UploadQueueGeneration::default();
        let batch = take_batch(&queue, &generation, Some("old".to_string()), 0, MAX_BATCH_SIZE).unwrap();

        requeue(&queue, &generation, batch.generation, batch.items);

        assert_eq!(paths(&queue), ["a", "b"]);
    }

    // The file changed while its batch was being uploaded and was queued
    // again; putting the failed attempt back as well would upload it twice.
    #[test]
    fn a_failed_file_that_was_queued_again_meanwhile_is_not_put_back_a_second_time() {
        let queue = queue_of(&["a", "b"]);
        let generation = UploadQueueGeneration::default();
        let mut batch =
            take_batch(&queue, &generation, Some("token".to_string()), 0, MAX_BATCH_SIZE).unwrap();
        queue.lock().push_back(UploadItem {
            path: "a".to_string(),
            relative_path: "a".to_string(),
            timestamp: 7,
            retry_count: 0,
            waiting_for_lock: false,
        });

        for item in &mut batch.items {
            item.retry_count = 1;
        }
        requeue(&queue, &generation, batch.generation, batch.items);

        assert_eq!(paths(&queue), ["a", "b"]);
        let queue = queue.lock();
        // The newer entry for `a` is the one kept
        assert_eq!(queue.get("a").map(|item| (item.timestamp, item.retry_count)), Some((7, 0)));
        assert_eq!(queue.get("b").map(|item| item.retry_count), Some(1));
    }

    // Queueing used to compare each file against every file already queued,
    // which is hours of work for a folder this size rather than a moment.
    #[test]
    fn queueing_a_very_large_number_of_files_does_not_walk_the_queue_for_each() {
        const FILES: u64 = 200_000;
        let started = std::time::Instant::now();
        let mut queue = KeyedQueue::new();

        for round in 0..2 {
            for file in 0..FILES {
                queue.push_back(UploadItem {
                    path: format!("/watched/folder/run-{:04}/reading-{file:07}.csv", file / 1000),
                    relative_path: String::new(),
                    timestamp: round,
                    retry_count: 0,
                    waiting_for_lock: false,
                });
            }
        }
        let taken = collect_ready_items(&mut queue, 0, MAX_BATCH_SIZE);

        assert_eq!(queue.len() + taken.len(), FILES as usize);
        assert!(queue.iter().all(|item| item.timestamp == 1));
        // Generous: this takes well under a second, and took minutes before
        assert!(started.elapsed() < Duration::from_secs(20), "took {:?}", started.elapsed());
    }

    fn patterns(patterns: &[&str]) -> Vec<String> {
        patterns.iter().map(|pattern| pattern.to_string()).collect()
    }

    #[test]
    fn an_ignore_pattern_applies_inside_subfolders() {
        let ignored = patterns(&["*.tmp", ".git/**", "node_modules/**", ".DS_Store"]);
        for path in [
            ".DS_Store",
            "run1/.DS_Store",
            "node_modules/pkg/index.js",
            "tools/node_modules/pkg/index.js",
            "a/b/.git/config",
            "a/scratch.tmp",
        ] {
            assert!(should_ignore_file(path, &ignored), "{path}");
        }
        for path in ["run1/data.csv", "git/config", "my.DS_Store.txt", "node_modules.txt"] {
            assert!(!should_ignore_file(path, &ignored), "{path}");
        }
    }

    #[test]
    fn an_ignore_pattern_matches_windows_separators() {
        let ignored = patterns(&[".git/**", "raw/*.bak"]);
        assert!(should_ignore_file(".git\\config", &ignored));
        assert!(should_ignore_file("run1\\raw\\old.bak", &ignored));
        assert!(!should_ignore_file("run1\\data.csv", &ignored));
    }

    fn item(path: &str, timestamp: u64) -> UploadItem {
        UploadItem {
            path: path.to_string(),
            relative_path: path.to_string(),
            timestamp,
            retry_count: 0,
            waiting_for_lock: false,
        }
    }

    #[test]
    fn a_file_waiting_to_retry_does_not_hold_back_the_files_behind_it() {
        let mut queue: KeyedQueue<UploadItem> =
            [item("retrying", now_millis() + 60_000), item("ready", 0)].into_iter().collect();

        let taken = collect_ready_items(&mut queue, 0, MAX_BATCH_SIZE);

        assert_eq!(taken.len(), 1);
        assert_eq!(taken[0].path, "ready");
        assert_eq!(queue.iter().map(|i| i.path.as_str()).collect::<Vec<_>>(), ["retrying"]);
    }

    #[test]
    fn a_batch_takes_no_more_than_its_limit_and_keeps_the_rest_in_order() {
        let mut queue: KeyedQueue<UploadItem> =
            [item("a", 0), item("b", 0), item("c", 0)].into_iter().collect();

        let taken = collect_ready_items(&mut queue, 0, 2);

        assert_eq!(taken.iter().map(|i| i.path.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(queue.iter().map(|i| i.path.as_str()).collect::<Vec<_>>(), ["c"]);
    }

    fn failure(status: Option<u16>) -> HttpFailure {
        HttpFailure {
            status: status.map(|status| reqwest::StatusCode::from_u16(status).unwrap()),
            message: String::new(),
        }
    }

    // One file the server cannot accept must not block the 999 sent with it.
    #[test]
    fn a_refused_batch_is_narrowed_down_to_the_file_the_server_refuses() {
        assert_eq!(
            classify_batch_failure(&failure(Some(400)), 1000),
            BatchFailure::TrySmallerBatch(500)
        );
        assert_eq!(
            classify_batch_failure(&failure(Some(400)), 2),
            BatchFailure::TrySmallerBatch(1)
        );
        assert_eq!(
            classify_batch_failure(&failure(Some(400)), 1),
            BatchFailure::FileRefused
        );
    }

    // No network, a server error, or a missing session user says nothing
    // about the files, so none of them is given up on.
    #[test]
    fn a_batch_that_failed_for_another_reason_is_kept_whole() {
        for status in [None, Some(500), Some(503), Some(404), Some(403), Some(429)] {
            for size in [1, 1000] {
                assert_eq!(
                    classify_batch_failure(&failure(status), size),
                    BatchFailure::TryAgainLater,
                    "{status:?} {size}"
                );
            }
        }
    }

    // Narrowing this down would fail every queued file, one request each,
    // for a problem with the session user.
    #[test]
    fn a_refusal_about_the_session_user_keeps_the_batch_whole() {
        let refusal = HttpFailure {
            status: Some(reqwest::StatusCode::BAD_REQUEST),
            message: r#"Batch presigned request failed with status 400 Bad Request: {"detail": "Multiple users found for user_123"}"#.to_string(),
        };
        for size in [1, 1000] {
            assert_eq!(
                classify_batch_failure(&refusal, size),
                BatchFailure::TryAgainLater,
                "{size}"
            );
        }
    }

    fn result(file_name: &str) -> FileCheckResult {
        FileCheckResult {
            file_name: file_name.to_string(),
            crc32c: None,
            status: STATUS_EXISTS.to_string(),
            file_id: file_name.to_string(),
            upload_url: None,
            error: None,
        }
    }

    #[test]
    fn a_file_the_server_left_out_of_its_answer_has_no_result() {
        let results = [result("a"), result("c")];

        assert_eq!(result_for(&results, 0, "a").unwrap().file_id, "a");
        assert!(result_for(&results, 1, "b").is_none());
        assert_eq!(result_for(&results, 2, "c").unwrap().file_id, "c");
    }

    // What the server sends for a path that is too long: no file id or URL.
    #[test]
    fn a_rejected_file_in_the_servers_answer_is_readable() {
        let response: GetPresignedBatchResponse = serde_json::from_str(
            r#"{"success": true, "message": "Processed 1 files", "files": [
                {"file_name": "a", "crc32c": "x", "status": "rejected", "file_id": "",
                 "upload_url": null, "error": "Path is too long"}]}"#,
        )
        .unwrap();

        assert_eq!(response.files[0].status, "rejected");
        assert_eq!(response.files[0].error.as_deref(), Some("Path is too long"));
    }

    struct TempFile(std::path::PathBuf);

    impl TempFile {
        fn new(content: &[u8]) -> Self {
            let path = std::env::temp_dir().join(format!(
                "labric-sync-upload-test-{}-{}",
                std::process::id(),
                now_millis() as u128 * 1000 + rand_suffix()
            ));
            std::fs::write(&path, content).unwrap();
            Self(path)
        }

        fn path(&self) -> String {
            self.0.to_string_lossy().to_string()
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn rand_suffix() -> u128 {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        NEXT.fetch_add(1, Ordering::SeqCst) as u128
    }

    fn empty_cache() -> HashCacheState {
        Arc::new(Mutex::new(HashCache::default()))
    }

    // The standard CRC32C check value, as the base64 big-endian form the
    // server compares against.
    #[test]
    fn a_file_is_hashed_as_the_server_expects() {
        let file = TempFile::new(b"123456789");
        assert_eq!(hash_file(&file.path()).unwrap(), "4waSgw==");
    }

    #[tokio::test]
    async fn a_file_is_prepared_with_its_hash_and_the_hash_is_remembered() {
        let file = TempFile::new(b"123456789");
        let cache = empty_cache();

        let Prepared::Ready(upload) = prepare_item(item(&file.path(), 0), &cache).await else {
            panic!("the file should be ready to upload");
        };

        assert_eq!(upload.check.crc32c.as_deref(), Some("4waSgw=="));
        assert_eq!(cache.lock().entries[&file.path()].crc32c, "4waSgw==");
        assert!(cache.lock().dirty);
    }

    // An unchanged file is not read again: the hash comes from the cache.
    #[tokio::test]
    async fn an_unchanged_file_is_not_read_again() {
        let file = TempFile::new(b"123456789");
        let metadata = std::fs::metadata(&file.0).unwrap();
        let cache = empty_cache();
        cache.lock().insert(
            file.path(),
            CachedHash {
                size: metadata.len(),
                modified_ns: modified_ns(&metadata),
                crc32c: "from-cache".to_string(),
            },
        );

        let Prepared::Ready(upload) = prepare_item(item(&file.path(), 0), &cache).await else {
            panic!("the file should be ready to upload");
        };

        assert_eq!(upload.check.crc32c.as_deref(), Some("from-cache"));
    }

    #[tokio::test]
    async fn a_file_that_changed_size_is_read_again() {
        let file = TempFile::new(b"123456789");
        let metadata = std::fs::metadata(&file.0).unwrap();
        let cache = empty_cache();
        cache.lock().insert(
            file.path(),
            CachedHash {
                size: metadata.len() + 1,
                modified_ns: modified_ns(&metadata),
                crc32c: "stale".to_string(),
            },
        );

        let Prepared::Ready(upload) = prepare_item(item(&file.path(), 0), &cache).await else {
            panic!("the file should be ready to upload");
        };

        assert_eq!(upload.check.crc32c.as_deref(), Some("4waSgw=="));
    }

    #[tokio::test]
    async fn a_deleted_file_is_gone_rather_than_failed() {
        let path = TempFile::new(b"x").path();

        let prepared = prepare_item(item(&path, 0), &empty_cache()).await;

        assert!(matches!(prepared, Prepared::Gone));
    }

    #[test]
    fn the_hash_cache_survives_a_restart() {
        let file = TempFile::new(b"");
        let mut cache = HashCache::load(Some(file.0.clone()));
        cache.insert(
            "/data/a.csv".to_string(),
            CachedHash {
                size: 9,
                modified_ns: 42,
                crc32c: "4waSgw==".to_string(),
            },
        );
        let (path, bytes) = cache.take_due_save().expect("a changed cache is due a save");
        std::fs::write(path, bytes).unwrap();
        assert!(cache.take_due_save().is_none(), "nothing changed since the save");

        let reloaded = HashCache::load(Some(file.0.clone()));

        assert_eq!(reloaded.get("/data/a.csv", 9, 42).as_deref(), Some("4waSgw=="));
        assert_eq!(reloaded.get("/data/a.csv", 10, 42), None);
        assert_eq!(reloaded.get("/data/a.csv", 9, 43), None);
    }

    #[test]
    fn each_retry_waits_longer_than_the_last() {
        assert!(retry_backoff(RETRY_DELAY, 2) > retry_backoff(RETRY_DELAY, 1));
    }

    // Storage refuses a signed-URL upload it cannot size, so the streamed body
    // must still go out with its length rather than chunked.
    #[tokio::test]
    async fn a_file_is_streamed_to_storage_with_its_length() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let content = vec![b'x'; 3 * HASH_READ_BUFFER_BYTES + 17];
        let file = TempFile::new(&content);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/upload", listener.local_addr().unwrap());
        let expected = content.len();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = vec![0u8; 64 * 1024];
            loop {
                let read = socket.read(&mut buffer).await.unwrap();
                request.extend_from_slice(&buffer[..read]);
                let head_end = request.windows(4).position(|w| w == b"\r\n\r\n");
                if read == 0 || head_end.is_some_and(|end| request.len() >= end + 4 + expected) {
                    break;
                }
            }
            socket
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                .await
                .unwrap();
            request
        });

        let upload = PreparedUpload {
            item: item(&file.path(), 0),
            content_type: "text/csv".to_string(),
            check: FileCheckItem {
                file_name: "a.csv".to_string(),
                content_type: "text/csv".to_string(),
                crc32c: None,
                file_created_at: None,
                file_modified_at: None,
            },
            size: expected as u64,
            modified_ns: modified_ns(&std::fs::metadata(file.path()).unwrap()),
        };
        let client = crate::http_client::create_shared_client();
        assert!(
            upload_file_put(&upload, &url, &client, Duration::from_secs(30))
                .await
                .is_ok()
        );

        let request = server.await.unwrap();
        let head_end = request.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&request[..head_end]).to_lowercase();
        assert!(head.contains(&format!("content-length: {expected}")), "{head}");
        assert!(head.contains("content-type: text/csv"), "{head}");
        assert!(!head.contains("transfer-encoding"), "{head}");
        assert_eq!(&request[head_end + 4..], &content[..]);
    }
}
