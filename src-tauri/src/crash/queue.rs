use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::SystemTime,
};

use uuid::Uuid;

// Bound pending report data to half a MiB per user.
const MAX_REPORTS: usize = 32;
const MAX_REPORT_BYTES: u64 = 16 * 1024;
const TEMP_NAME: &str = "report.tmp";

pub(super) fn lock(directory: &Path, name: &str) -> io::Result<File> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(directory)?;

    let metadata = fs::symlink_metadata(directory)?;
    if !metadata.is_dir() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(directory.join(name))
}

pub(super) fn pending(directory: &Path) -> io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(directory)?.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("json")
            && path
                .file_stem()
                .and_then(|name| name.to_str())
                .is_some_and(|name| Uuid::parse_str(name).is_ok())
            && entry.file_type().is_ok_and(|kind| kind.is_file())
        {
            let modified = entry.metadata().and_then(|metadata| metadata.modified());
            files.push((modified.unwrap_or(SystemTime::UNIX_EPOCH), path));
        }
    }
    files.sort_unstable();
    Ok(files.into_iter().map(|(_, path)| path).collect())
}

pub(super) fn save(directory: &Path, body: &[u8]) -> io::Result<()> {
    if body.len() as u64 > MAX_REPORT_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let lock = lock(directory, "queue.lock")?;
    lock.lock()?;

    // Every writer holds queue.lock, so a surviving temporary file is incomplete.
    let _ = fs::remove_file(directory.join(TEMP_NAME));
    let mut file = tempfile::Builder::new()
        .prefix(TEMP_NAME)
        .rand_bytes(0)
        .tempfile_in(directory)?;
    file.write_all(body)?;
    file.as_file().sync_all()?;

    let pending = pending(directory)?;
    let remove = (pending.len() + 1).saturating_sub(MAX_REPORTS);
    for oldest in pending.into_iter().take(remove) {
        match fs::remove_file(oldest) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }

    let path = directory.join(format!("{}.json", Uuid::new_v4()));
    file.persist(path)?;
    #[cfg(unix)]
    File::open(directory)?.sync_all()?;
    Ok(())
}

pub(super) fn read(path: &Path) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    File::open(path)?
        .take(MAX_REPORT_BYTES + 1)
        .read_to_end(&mut body)?;
    if body.is_empty() || body.len() as u64 > MAX_REPORT_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_write_does_not_enter_the_bounded_queue() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("crashes");
        lock(&directory, "queue.lock").unwrap();
        fs::write(directory.join(TEMP_NAME), b"partial").unwrap();
        for event in 0..=MAX_REPORTS {
            save(&directory, format!("crash {event}").as_bytes()).unwrap();
        }

        assert!(!directory.join(TEMP_NAME).exists());
        let paths = pending(&directory).unwrap();
        assert_eq!(paths.len(), MAX_REPORTS);
        let newest = format!("crash {MAX_REPORTS}");
        assert!(paths
            .iter()
            .any(|path| read(path).unwrap() == newest.as_bytes()));
    }
}
