//! What the watcher makes of real changes on disk, with the operating
//! system's own watcher underneath (FSEvents on macOS, inotify on Linux,
//! ReadDirectoryChangesW on Windows): which files end up queued for upload,
//! and what the window is told happened to them.
//!
//! Lives in an integration test target for the same reason as
//! watch_supersede.rs: on Windows the test binary needs the Common Controls
//! v6 manifest that build.rs injects via `rustc-link-arg-tests`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tauri::test::{mock_builder, mock_context, noop_assets, MockRuntime};
use tauri::Manager;
use uuid::Uuid;

use labric_sync_lib::{
    change_type, is_create_or_rename, queue_files_in_new_folder, start_watching_impl, FileChangeLog,
    UploadConfig, UploadConfigState, UploadQueue, UploadStatusLog, WalkedFolders, WatchGeneration,
    WatchStartOutcome, WatcherState,
};

const PATIENCE: Duration = Duration::from_secs(15);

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
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A folder being watched the way the app watches it.
struct Watched {
    app: tauri::App<MockRuntime>,
    /// The folder as the user chose it
    folder: PathBuf,
    queue: UploadQueue,
    // Held to the end of the test: dropping it stops the watcher
    _watcher: WatcherState,
}

impl Watched {
    fn start(folder: &Path) -> Self {
        let app = mock_builder()
            .plugin(tauri_plugin_store::Builder::default().build())
            .manage(FileChangeLog::default())
            .manage(UploadStatusLog::default())
            .build(mock_context(noop_assets()))
            .expect("failed to build mock app");
        let queue = UploadQueue::default();
        let config: UploadConfigState = Arc::new(Mutex::new(UploadConfig::default()));
        let watcher: WatcherState = Arc::new(Mutex::new(None));
        let generation: WatchGeneration = Arc::new(AtomicU64::new(1));
        let outcome = start_watching_impl(
            folder.to_string_lossy().to_string(),
            app.handle(),
            &watcher,
            &queue,
            &config,
            &Arc::new(Mutex::new(None)),
            &generation,
            1,
        )
        .expect("start failed");
        assert!(matches!(outcome, WatchStartOutcome::Started));

        let watched = Self {
            app,
            folder: folder.to_path_buf(),
            queue,
            _watcher: watcher,
        };
        // Let reports of the fixture's own creation, which the operating
        // system may still deliver, arrive before the test starts looking
        std::thread::sleep(Duration::from_millis(300));
        watched.forget();
        watched
    }

    /// Empties the queue and the change log, so what follows is judged on
    /// its own.
    fn forget(&self) {
        self.queue.lock().clear();
        self.app.state::<FileChangeLog>().lock().clear();
    }

    /// A `/`-separated path under the folder, with the separator the
    /// operating system reports paths in.
    fn path(&self, relative: &str) -> PathBuf {
        relative.split('/').fold(self.folder.clone(), |path, part| path.join(part))
    }

    fn queued(&self) -> Vec<String> {
        self.queue.lock().iter().map(|item| item.relative_path.clone()).collect()
    }

    fn is_queued(&self, relative: &str) -> bool {
        let path = self.path(relative).to_string_lossy().to_string();
        self.queue.lock().contains(&path)
    }

    /// What the window was last told happened to this path, if anything.
    fn change(&self, relative: &str) -> Option<String> {
        let path = self.path(relative).to_string_lossy().to_string();
        let log = self.app.state::<FileChangeLog>();
        let log = log.lock();
        log.get(&path).map(|change| change.event_type.clone())
    }

    fn changes(&self) -> Vec<(String, String)> {
        let log = self.app.state::<FileChangeLog>();
        let log = log.lock();
        log.iter().map(|c| (c.path.clone(), c.event_type.clone())).collect()
    }

    fn wait_until(&self, what: &str, met: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + PATIENCE;
        while !met(self) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting until {what}\nqueued: {:?}\nchanges: {:?}",
                self.queued(),
                self.changes()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_queued(&self, relative: &str) {
        self.wait_until(&format!("{relative} is queued"), |w| w.is_queued(relative));
    }

    fn wait_change(&self, relative: &str, event_type: &str) {
        self.wait_until(&format!("{relative} is reported as {event_type}"), |w| {
            w.change(relative).as_deref() == Some(event_type)
        });
    }
}

fn watched_folder() -> (TempDir, Watched) {
    let dir = TempDir::new();
    fs::create_dir(dir.path().join("sub")).unwrap();
    fs::write(dir.path().join("sub").join("existing.txt"), "x").unwrap();
    let watched = Watched::start(dir.path());
    (dir, watched)
}

#[test]
fn a_new_file_is_queued() {
    let (_dir, watched) = watched_folder();

    fs::write(watched.path("new.txt"), "x").unwrap();

    watched.wait_queued("new.txt");
    assert!(matches!(watched.change("new.txt").as_deref(), Some("created" | "modified")));
}

#[test]
fn a_changed_file_is_queued() {
    let (_dir, watched) = watched_folder();

    fs::write(watched.path("sub/existing.txt"), "changed").unwrap();

    watched.wait_queued("sub/existing.txt");
    assert!(matches!(
        watched.change("sub/existing.txt").as_deref(),
        Some("created" | "modified")
    ));
}

// The watcher that kept a descriptor per file only began watching a new
// folder some time after it appeared, and missed files written straight away.
// macOS only: the Linux watcher also adds new folders one at a time.
#[cfg(target_os = "macos")]
#[test]
fn a_file_written_straight_into_a_new_folder_is_queued() {
    let (_dir, watched) = watched_folder();

    fs::create_dir_all(watched.path("fresh/deeper")).unwrap();
    fs::write(watched.path("fresh/deeper/inner.txt"), "x").unwrap();

    watched.wait_queued("fresh/deeper/inner.txt");
}

#[test]
fn a_deleted_file_is_reported_as_deleted_and_not_queued() {
    let (_dir, watched) = watched_folder();

    fs::remove_file(watched.path("sub/existing.txt")).unwrap();

    watched.wait_change("sub/existing.txt", "deleted");
    assert!(!watched.is_queued("sub/existing.txt"));
}

// macOS reports a file created and deleted in quick succession as one event
// saying both; going by the word "created" would list a file that is gone.
#[test]
fn a_file_created_and_deleted_at_once_ends_up_reported_as_deleted() {
    let (_dir, watched) = watched_folder();

    fs::write(watched.path("brief.txt"), "x").unwrap();
    fs::remove_file(watched.path("brief.txt")).unwrap();

    watched.wait_change("brief.txt", "deleted");
    // Whatever else was reported about it has arrived by now
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(watched.change("brief.txt").as_deref(), Some("deleted"));
}

// ...and a file deleted and written again as one event saying created,
// removed and modified; going by the word "removed" would list a file that is
// there as deleted, and not upload its new content.
#[test]
fn a_file_deleted_and_written_again_is_queued_and_not_reported_as_deleted() {
    let (_dir, watched) = watched_folder();

    fs::remove_file(watched.path("sub/existing.txt")).unwrap();
    fs::write(watched.path("sub/existing.txt"), "again").unwrap();

    watched.wait_queued("sub/existing.txt");
    std::thread::sleep(Duration::from_millis(500));
    assert!(matches!(
        watched.change("sub/existing.txt").as_deref(),
        Some("created" | "modified")
    ));
}

#[test]
fn a_renamed_file_is_queued_under_its_new_name_and_its_old_name_reported_deleted() {
    let (_dir, watched) = watched_folder();

    fs::rename(watched.path("sub/existing.txt"), watched.path("sub/renamed.txt")).unwrap();

    watched.wait_queued("sub/renamed.txt");
    watched.wait_change("sub/existing.txt", "deleted");
    assert!(!watched.is_queued("sub/existing.txt"));
}

#[test]
fn a_file_moved_in_from_outside_is_queued() {
    let (_dir, watched) = watched_folder();
    let outside = TempDir::new();
    fs::write(outside.path().join("single.txt"), "x").unwrap();

    fs::rename(outside.path().join("single.txt"), watched.path("single.txt")).unwrap();

    watched.wait_queued("single.txt");
}

#[cfg(target_os = "macos")]
#[test]
fn a_file_created_in_a_folder_moved_in_from_outside_is_queued() {
    let (_dir, watched) = watched_folder();
    let outside = TempDir::new();
    fs::create_dir(outside.path().join("moved")).unwrap();
    fs::rename(outside.path().join("moved"), watched.path("moved")).unwrap();

    fs::write(watched.path("moved/after.txt"), "x").unwrap();

    watched.wait_queued("moved/after.txt");
}

// The operating system reports a folder that is moved in as one change, to
// the folder; nothing is reported for the files that came with it.
#[test]
fn the_files_in_a_folder_moved_in_from_outside_are_queued() {
    let (_dir, watched) = watched_folder();
    let outside = TempDir::new();
    fs::create_dir_all(outside.path().join("moved/deeper")).unwrap();
    fs::write(outside.path().join("moved/top.txt"), "x").unwrap();
    fs::write(outside.path().join("moved/deeper/inner.txt"), "x").unwrap();

    fs::rename(outside.path().join("moved"), watched.path("moved")).unwrap();

    watched.wait_queued("moved/top.txt");
    watched.wait_queued("moved/deeper/inner.txt");
    assert_eq!(watched.change("moved/deeper/inner.txt").as_deref(), Some("created"));
}

#[test]
fn the_files_in_a_renamed_folder_are_queued_under_its_new_name() {
    let (_dir, watched) = watched_folder();

    fs::rename(watched.path("sub"), watched.path("renamed")).unwrap();

    watched.wait_queued("renamed/existing.txt");
    assert!(!watched.is_queued("sub/existing.txt"));
}

// A change to the folder itself that leaves its contents where they were
// (its permissions, its modified time) must not walk it again.
#[test]
fn only_a_create_or_a_rename_says_a_path_appeared() {
    use notify::event::{CreateKind, DataChange, MetadataKind, ModifyKind, RemoveKind, RenameMode};
    use notify::EventKind::{Access, Any, Create, Modify, Other, Remove};

    assert!(is_create_or_rename(&Create(CreateKind::Folder)));
    assert!(is_create_or_rename(&Create(CreateKind::Any)));
    for mode in [RenameMode::Any, RenameMode::To, RenameMode::Both] {
        assert!(is_create_or_rename(&Modify(ModifyKind::Name(mode))));
    }
    // The name it was renamed from: the opposite of appearing
    assert!(!is_create_or_rename(&Modify(ModifyKind::Name(RenameMode::From))));

    for kind in [
        Modify(ModifyKind::Metadata(MetadataKind::Permissions)),
        Modify(ModifyKind::Metadata(MetadataKind::WriteTime)),
        Modify(ModifyKind::Data(DataChange::Content)),
        Modify(ModifyKind::Any),
        Remove(RemoveKind::Folder),
        Access(notify::event::AccessKind::Any),
        Any,
        Other,
    ] {
        assert!(!is_create_or_rename(&kind), "{kind:?}");
    }
}

// macOS goes on calling a folder created for a few seconds after it was, so
// a change to its details in that while looks like a second appearance.
#[cfg(unix)]
#[test]
fn a_change_to_the_details_of_a_folder_that_just_appeared_does_not_queue_its_files_again() {
    let (_dir, watched) = watched_folder();
    let outside = TempDir::new();
    fs::create_dir(outside.path().join("moved")).unwrap();
    fs::write(outside.path().join("moved/inner.txt"), "x").unwrap();
    fs::rename(outside.path().join("moved"), watched.path("moved")).unwrap();
    watched.wait_queued("moved/inner.txt");
    watched.forget();

    let moved = fs::File::open(watched.path("moved")).unwrap();
    moved.set_modified(std::time::SystemTime::now() - Duration::from_secs(3600)).unwrap();
    // Something reported after it, to know the change above has been handled
    fs::write(watched.path("marker.txt"), "x").unwrap();

    watched.wait_queued("marker.txt");
    std::thread::sleep(Duration::from_millis(300));
    assert!(!watched.is_queued("moved/inner.txt"));
}

#[cfg(unix)]
#[test]
fn a_folder_that_appeared_is_walked_once_until_it_goes_or_is_replaced() {
    let dir = TempDir::new();
    let folder = dir.path().join("new");
    let path = folder.to_string_lossy().to_string();
    fs::create_dir(&folder).unwrap();
    let mut walked = WalkedFolders::default();

    assert!(walked.should_walk(&path));
    assert!(!walked.should_walk(&path));

    // Reported gone, itself or a folder it is inside, and back
    walked.forget(&path);
    assert!(walked.should_walk(&path));
    walked.forget(&dir.path().to_string_lossy());
    assert!(walked.should_walk(&path));
    // Something else going leaves it remembered
    walked.forget(&dir.path().join("new-er").to_string_lossy());
    assert!(!walked.should_walk(&path));

    let inside = folder.join("inside").to_string_lossy().to_string();
    let named_alike = dir.path().join("new-er").to_string_lossy().to_string();
    fs::create_dir(&inside).unwrap();
    fs::create_dir(&named_alike).unwrap();
    assert!(walked.should_walk(&inside));
    assert!(walked.should_walk(&named_alike));
    walked.forget(&path);
    assert!(walked.should_walk(&inside));
    assert!(!walked.should_walk(&named_alike));
    assert!(walked.should_walk(&path));

    fs::create_dir(dir.path().join("other")).unwrap();
    fs::rename(&folder, dir.path().join("aside")).unwrap();
    fs::rename(dir.path().join("other"), &folder).unwrap();
    assert!(walked.should_walk(&path));
}

fn new_folder_fixture() -> (TempDir, tauri::App<MockRuntime>, UploadQueue) {
    let dir = TempDir::new();
    fs::create_dir_all(dir.path().join("new/deeper")).unwrap();
    fs::write(dir.path().join("new/top.txt"), "x").unwrap();
    fs::write(dir.path().join("new/deeper/inner.txt"), "x").unwrap();
    fs::write(dir.path().join("beside.txt"), "x").unwrap();
    let app = mock_builder()
        .manage(FileChangeLog::default())
        .manage(UploadStatusLog::default())
        .build(mock_context(noop_assets()))
        .expect("failed to build mock app");
    (dir, app, UploadQueue::default())
}

fn queue_new_folder(
    dir: &TempDir,
    relative: &str,
    app: &tauri::App<MockRuntime>,
    queue: &UploadQueue,
    config: UploadConfig,
    is_superseded: &impl Fn() -> bool,
) -> Vec<String> {
    queue_files_in_new_folder(
        &dir.path().join(relative).to_string_lossy(),
        &dir.path().to_string_lossy(),
        queue,
        &Arc::new(Mutex::new(config)),
        app.handle(),
        is_superseded,
    );
    // Windows separates the folders of a path its own way
    let mut queued: Vec<String> = queue.lock().iter().map(|item| item.relative_path.replace('\\', "/")).collect();
    queued.sort();
    queued
}

#[test]
fn a_new_folders_files_are_queued_by_their_path_in_the_watched_folder() {
    let (dir, app, queue) = new_folder_fixture();

    let queued = queue_new_folder(&dir, "new", &app, &queue, UploadConfig::default(), &|| false);

    assert_eq!(queued, ["new/deeper/inner.txt", "new/top.txt"]);
}

// "Ignore existing files" is about what was in the watched folder when
// watching began; a folder that arrives later brings new files.
#[test]
fn a_new_folders_files_are_queued_even_when_existing_files_are_ignored() {
    let (dir, app, queue) = new_folder_fixture();
    let config = UploadConfig {
        ignore_existing_files: true,
        ..UploadConfig::default()
    };

    let queued = queue_new_folder(&dir, "new", &app, &queue, config, &|| false);

    assert_eq!(queued, ["new/deeper/inner.txt", "new/top.txt"]);
}

#[test]
fn a_new_folder_queues_nothing_for_a_watch_that_was_stopped_or_replaced() {
    let (dir, app, queue) = new_folder_fixture();

    let queued = queue_new_folder(&dir, "new", &app, &queue, UploadConfig::default(), &|| true);

    assert!(queued.is_empty(), "{queued:?}");
}

#[test]
fn a_new_file_is_not_treated_as_a_folder() {
    let (dir, app, queue) = new_folder_fixture();

    let queued = queue_new_folder(&dir, "beside.txt", &app, &queue, UploadConfig::default(), &|| false);

    assert!(queued.is_empty(), "{queued:?}");
}

// The initial scan does not follow a link back up the tree; followed here it
// would list the whole watched folder a second time, under the link.
#[cfg(unix)]
#[test]
fn a_new_link_to_a_folder_it_is_inside_is_not_followed() {
    let (dir, app, queue) = new_folder_fixture();
    std::os::unix::fs::symlink(dir.path(), dir.path().join("new/back")).unwrap();

    let queued = queue_new_folder(&dir, "new/back", &app, &queue, UploadConfig::default(), &|| false);

    assert!(queued.is_empty(), "{queued:?}");
}

// ...nor a link, inside the new folder, that leads out of it to somewhere
// else in the watched folder: those files are already there, and following
// it would queue them again as new ones under the link.
#[cfg(unix)]
#[test]
fn a_link_in_a_new_folder_to_elsewhere_in_the_watched_folder_is_not_followed() {
    let (dir, app, queue) = new_folder_fixture();
    fs::create_dir(dir.path().join("old")).unwrap();
    fs::write(dir.path().join("old/already.txt"), "x").unwrap();
    std::os::unix::fs::symlink(dir.path(), dir.path().join("new/to-watched")).unwrap();
    std::os::unix::fs::symlink("..", dir.path().join("new/deeper/up")).unwrap();
    std::os::unix::fs::symlink(dir.path().join("old"), dir.path().join("new/beside")).unwrap();
    // A link that stays inside the new folder is followed as the scan would
    fs::create_dir(dir.path().join("new/deeper/kept")).unwrap();
    fs::write(dir.path().join("new/deeper/kept/k.txt"), "x").unwrap();
    std::os::unix::fs::symlink(dir.path().join("new/deeper/kept"), dir.path().join("new/within")).unwrap();

    let queued = queue_new_folder(&dir, "new", &app, &queue, UploadConfig::default(), &|| false);

    let under_a_link = |path: &&String| ["to-watched", "/up/", "beside"].iter().any(|link| path.contains(link));
    assert_eq!(queued.iter().filter(under_a_link).collect::<Vec<_>>(), Vec::<&String>::new());
    assert!(queued.contains(&"new/top.txt".to_string()));
    assert!(queued.contains(&"new/deeper/inner.txt".to_string()));
    assert!(queued.contains(&"new/within/k.txt".to_string()));
}

// With a descriptor per file, files written faster than they could be opened
// were missed.
#[cfg(target_os = "macos")]
#[test]
fn every_file_of_a_burst_is_queued() {
    let (_dir, watched) = watched_folder();

    fs::create_dir(watched.path("burst")).unwrap();
    for i in 0..2000 {
        fs::write(watched.path(&format!("burst/f{i:04}.txt")), "x").unwrap();
    }

    watched.wait_until("all 2000 files are queued", |w| {
        w.queue.lock().iter().filter(|item| item.relative_path.contains("f")).count() >= 2000
    });
    for i in [0, 1, 999, 1998, 1999] {
        assert!(watched.is_queued(&format!("burst/f{i:04}.txt")));
    }
}

// macOS reports changes by their real location. A folder chosen through a
// link (as anything under /tmp or /var is) must still list each file once,
// under the folder as chosen, with a path relative to it.
#[cfg(unix)]
#[test]
fn a_change_in_a_folder_chosen_through_a_link_is_reported_under_the_chosen_folder() {
    let real = TempDir::new();
    let links = TempDir::new();
    let chosen = links.path().join("chosen");
    std::os::unix::fs::symlink(real.path(), &chosen).unwrap();
    fs::write(real.path().join("existing.txt"), "x").unwrap();
    let watched = Watched::start(&chosen);

    fs::write(real.path().join("new.txt"), "x").unwrap();

    watched.wait_queued("new.txt");
    assert_eq!(watched.queued(), ["new.txt"]);
    let chosen = chosen.to_string_lossy().to_string();
    for (path, _) in watched.changes() {
        assert!(path.starts_with(&chosen), "{path} is not under {chosen}");
    }
}

#[test]
fn a_change_is_named_by_whether_the_path_is_still_there() {
    use notify::event::{CreateKind, DataChange, ModifyKind, RemoveKind, RenameMode};
    use notify::EventKind::{Access, Any, Create, Modify, Other, Remove};

    let created = Create(CreateKind::File);
    let written = Modify(ModifyKind::Data(DataChange::Content));
    let renamed = Modify(ModifyKind::Name(RenameMode::Any));
    let removed = Remove(RemoveKind::File);

    assert_eq!(change_type(&created, true), "created");
    assert_eq!(change_type(&written, true), "modified");
    assert_eq!(change_type(&renamed, true), "modified");
    // Reported removed, yet there: it was written again since
    assert_eq!(change_type(&removed, true), "modified");
    // Reported created, written or renamed, yet gone
    for kind in [&created, &written, &renamed, &removed] {
        assert_eq!(change_type(kind, false), "deleted");
    }
    for kind in [Any, Other, Access(notify::event::AccessKind::Any)] {
        assert_eq!(change_type(&kind, true), "other");
        assert_eq!(change_type(&kind, false), "other");
    }
}

#[cfg(unix)]
#[test]
fn a_path_reported_by_its_real_location_is_read_under_the_chosen_folder() {
    use labric_sync_lib::under_chosen_folder;

    let chosen = Path::new("/tmp/data");
    let real = Path::new("/private/tmp/data");
    let under = |path: &str, real: Option<&Path>| {
        under_chosen_folder(PathBuf::from(path), chosen, real).to_string_lossy().to_string()
    };

    assert_eq!(under("/private/tmp/data/run1/a.csv", Some(real)), "/tmp/data/run1/a.csv");
    assert_eq!(under("/private/tmp/data", Some(real)), "/tmp/data");
    // Already under the chosen folder
    assert_eq!(under("/tmp/data/run1/a.csv", Some(real)), "/tmp/data/run1/a.csv");
    // A folder whose name merely starts the same way is not inside it
    assert_eq!(under("/private/tmp/data-old/a.csv", Some(real)), "/private/tmp/data-old/a.csv");
    // Somewhere else entirely, or no real location known
    assert_eq!(under("/elsewhere/a.csv", Some(real)), "/elsewhere/a.csv");
    assert_eq!(under("/private/tmp/data/a.csv", None), "/private/tmp/data/a.csv");
}
