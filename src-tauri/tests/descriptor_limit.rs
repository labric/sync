//! A folder with more files than the process may hold open can still be
//! watched. On macOS the kqueue watcher opened every file in the folder and
//! failed to start with "Too many open files" once it ran out; a process may
//! hold 61,440 by default, so any folder past that could not be watched.
//!
//! This test lowers the limit for its whole process, so it is alone in this
//! file: each integration test file is a process of its own.

#![cfg(unix)]

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tauri::test::{mock_builder, mock_context, noop_assets};
use uuid::Uuid;

use labric_sync_lib::{
    start_watching_impl, UploadConfig, UploadConfigState, UploadQueue, WatchGeneration,
    WatchStartOutcome, WatcherState,
};

const DESCRIPTOR_LIMIT: u64 = 256;
const FILES: usize = 1000;

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn lower_descriptor_limit() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: both calls are given a valid, exclusively borrowed rlimit
    unsafe {
        assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit), 0);
        limit.rlim_cur = DESCRIPTOR_LIMIT as libc::rlim_t;
        assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &limit), 0);
    }
}

#[test]
fn a_folder_with_more_files_than_descriptors_can_be_watched() {
    let dir = TempDir(std::env::temp_dir().join(format!("labric-sync-test-{}", Uuid::new_v4())));
    fs::create_dir_all(dir.0.join("sub")).unwrap();
    for i in 0..FILES {
        fs::write(dir.0.join("sub").join(format!("f{i:04}.txt")), "x").unwrap();
    }
    let app = mock_builder()
        .plugin(tauri_plugin_store::Builder::default().build())
        .build(mock_context(noop_assets()))
        .expect("failed to build mock app");
    let queue = UploadQueue::default();
    let config: UploadConfigState = Arc::new(Mutex::new(UploadConfig::default()));
    // Held to the end of the test: dropping it stops the watcher
    let watcher: WatcherState = Arc::new(Mutex::new(None));
    let generation: WatchGeneration = Arc::new(AtomicU64::new(1));
    lower_descriptor_limit();

    let outcome = start_watching_impl(
        dir.0.to_string_lossy().to_string(),
        app.handle(),
        &watcher,
        &queue,
        &config,
        &Arc::new(Mutex::new(None)),
        &generation,
        1,
    )
    .expect("the folder could not be watched");

    assert!(matches!(outcome, WatchStartOutcome::Started));
    assert_eq!(queue.lock().len(), FILES);

    // And the watch works: a change made now is picked up
    let late = dir.0.join("sub").join("late.txt");
    fs::write(&late, "x").unwrap();
    let late = late.to_string_lossy().to_string();
    let deadline = Instant::now() + Duration::from_secs(15);
    while !queue.lock().contains(&late) {
        assert!(Instant::now() < deadline, "a change after the start was not queued");
        std::thread::sleep(Duration::from_millis(20));
    }
}
