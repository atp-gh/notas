//! Small filesystem helpers shared by configuration and sync state.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use uuid::Uuid;

/// Write `bytes` to `path` atomically: a temp file in the same directory is written, synced,
/// optionally assigned `mode` (Unix), and renamed over the target.
pub fn write_atomic_file(path: &Path, bytes: &[u8], mode: Option<u32>) -> std::io::Result<()> {
    write_atomic_file_inner(path, bytes, mode, true)
}

/// Write `bytes` to `path` atomically without forcing the file or directory to stable storage.
///
/// Use for best-effort preferences whose latest value may be discarded on power loss.
/// Notes, configuration, and sync state keep synced writes through [`write_atomic_file`].
pub fn write_atomic_file_unsynced(
    path: &Path,
    bytes: &[u8],
    mode: Option<u32>,
) -> std::io::Result<()> {
    write_atomic_file_inner(path, bytes, mode, false)
}

fn write_atomic_file_inner(
    path: &Path,
    bytes: &[u8],
    mode: Option<u32>,
    sync: bool,
) -> std::io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path has no parent directory",
        )
    })?;
    fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("notas");
    let temp = parent.join(format!(".{file_name}.tmp-{}", Uuid::now_v7()));
    let result = (|| -> std::io::Result<()> {
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        if let Some(mode) = mode {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(mode);
        }
        #[cfg(not(unix))]
        let _ = mode;
        let mut file = options.open(&temp)?;
        file.write_all(bytes)?;
        if sync {
            file.sync_all()?;
        }
        #[cfg(unix)]
        if let Some(mode) = mode {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&temp, fs::Permissions::from_mode(mode))?;
        }
        replace_file(&temp, path)?;
        if sync && let Ok(dir) = fs::File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Replace `to` with `from`.
#[cfg(not(windows))]
pub(crate) fn replace_file(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::rename(from, to)
}

/// Replace `to` with `from`, retrying while another process still holds one of the files open.
///
/// Antivirus scanners, search indexers, and sync clients briefly open freshly written files or
/// the destination without sharing deletion, which makes the rename fail until they close it.
/// Only the Win32 errors such holders produce are retried, and the bounded backoff keeps a
/// permanently blocked file from stalling the caller for more than about a second.
#[cfg(windows)]
pub(crate) fn replace_file(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::thread::sleep;
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION,
    };

    const ATTEMPTS: u32 = 10;
    const FIRST_DELAY: Duration = Duration::from_millis(10);
    const MAX_DELAY: Duration = Duration::from_millis(200);
    /// Win32 errors reported while another process holds a file without sharing deletion.
    const BUSY_ERRORS: [i32; 3] = [
        ERROR_SHARING_VIOLATION as i32,
        ERROR_LOCK_VIOLATION as i32,
        ERROR_ACCESS_DENIED as i32,
    ];

    let mut attempt = 0;
    let mut delay = FIRST_DELAY;
    loop {
        attempt += 1;
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(error)
                if attempt < ATTEMPTS
                    && BUSY_ERRORS.contains(&error.raw_os_error().unwrap_or_default()) =>
            {
                sleep(delay);
                delay = (delay * 2).min(MAX_DELAY);
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_creates_parents_and_replaces_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/state.json");
        write_atomic_file(&path, b"first", None).unwrap();
        write_atomic_file(&path, b"second", None).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second");
        assert_eq!(fs::read_dir(dir.path().join("nested")).unwrap().count(), 1);
    }

    #[test]
    fn unsynced_atomic_write_replaces_content_without_leaving_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/ui_state.json");
        write_atomic_file_unsynced(&path, b"first", Some(0o600)).unwrap();
        write_atomic_file_unsynced(&path, b"second", Some(0o600)).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second");
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    /// A reader that does not share deletion blocks replacement the way antivirus scanners and
    /// sync clients do; the write must wait for it instead of failing.
    #[cfg(windows)]
    #[test]
    fn atomic_write_waits_for_a_reader_that_blocks_replacement() {
        use std::os::windows::fs::OpenOptionsExt;
        use std::thread::{sleep, spawn};
        use std::time::Duration;
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        write_atomic_file(&path, b"first", None).unwrap();
        let blocker = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&path)
            .unwrap();
        let target = path.clone();
        let writer = spawn(move || write_atomic_file(&target, b"second", None));
        sleep(Duration::from_millis(300));
        assert!(
            !writer.is_finished(),
            "replacement must wait for the reader"
        );
        drop(blocker);
        writer.join().unwrap().unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second");
    }
}
