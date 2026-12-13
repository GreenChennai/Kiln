//! Same-directory atomic file replacement shared by project exporters.

use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);
const TEMP_NAME_ATTEMPTS: usize = 128;

/// Write bytes to a unique temporary sibling, flush it, then atomically replace `path`.
///
/// The temporary file uses `create_new` and a process-local counter, so concurrent
/// exports cannot truncate each other's partial output. Any failed write or rename
/// removes its temporary file and leaves the previous destination untouched.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_cancellable(path, bytes, || false, || true)
}

/// Write an atomic sibling file while polling for cancellation in bounded chunks.
///
/// `begin_commit` is the linearization point immediately before rename: it must
/// atomically reject a pending cancellation or mark the destination commit as started.
/// Cancellation returns [`io::ErrorKind::Interrupted`], removes the temporary sibling,
/// and leaves any previous destination untouched.
pub fn write_atomic_cancellable<IsCancelled, BeginCommit>(
    path: &Path,
    bytes: &[u8],
    mut is_cancelled: IsCancelled,
    mut begin_commit: BeginCommit,
) -> io::Result<()>
where
    IsCancelled: FnMut() -> bool,
    BeginCommit: FnMut() -> bool,
{
    const CHUNK_BYTES: usize = 1024 * 1024;
    let cancelled_error =
        || io::Error::new(std::io::ErrorKind::Interrupted, "atomic write cancelled");
    if is_cancelled() {
        return Err(cancelled_error());
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    for _ in 0..TEMP_NAME_ATTEMPTS {
        if is_cancelled() {
            return Err(cancelled_error());
        }
        let temp_id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let temp_path: PathBuf = parent.join(format!(".vb-tmp-{}-{temp_id}", std::process::id()));
        let mut file = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };

        let write_result = (|| {
            for chunk in bytes.chunks(CHUNK_BYTES) {
                if is_cancelled() {
                    return Err(cancelled_error());
                }
                file.write_all(chunk)?;
            }
            file.sync_all()?;
            if is_cancelled() || !begin_commit() {
                return Err(cancelled_error());
            }
            Ok(())
        })();
        drop(file);
        if let Err(error) = write_result {
            let _ = fs::remove_file(&temp_path);
            return Err(error);
        }
        if let Err(error) = fs::rename(&temp_path, path) {
            let _ = fs::remove_file(&temp_path);
            return Err(error);
        }
        return Ok(());
    }

    Err(io::Error::new(
        ErrorKind::AlreadyExists,
        "could not allocate a unique atomic-write temporary file",
    ))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::{write_atomic, write_atomic_cancellable};

    static NEXT_TEST_ID: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let id = NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("vellumb-atomic-{}-{id}", std::process::id()));
            fs::create_dir_all(&path).expect("create atomic-write test directory");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn atomically_creates_and_replaces_target() {
        let directory = TempDir::new();
        let target = directory.0.join("export.svg");
        write_atomic(&target, b"old-complete").expect("create output");
        write_atomic(&target, b"new-complete").expect("replace output");
        assert_eq!(
            fs::read(target).expect("read final target"),
            b"new-complete"
        );
        assert_eq!(
            fs::read_dir(&directory.0)
                .expect("list output directory")
                .count(),
            1,
            "temporary siblings are removed after replacement"
        );
    }

    #[test]
    fn failed_write_does_not_create_output_or_temporary_sibling() {
        let directory = TempDir::new();
        let target = directory.0.join("missing").join("export.png");
        assert!(write_atomic(&target, b"image").is_err());
        assert!(!target.exists());
        assert_eq!(
            fs::read_dir(&directory.0)
                .expect("list output directory")
                .count(),
            0
        );
    }

    #[test]
    fn cancellation_during_chunked_write_preserves_target_and_cleans_temporary_file() {
        let directory = TempDir::new();
        let target = directory.0.join("export.gif");
        fs::write(&target, b"old-complete").expect("create prior output");
        let bytes = vec![b'x'; 3 * 1024 * 1024];
        let mut cancellation_checks = 0;
        let mut commit_called = false;

        let error = write_atomic_cancellable(
            &target,
            &bytes,
            || {
                cancellation_checks += 1;
                cancellation_checks >= 4
            },
            || {
                commit_called = true;
                true
            },
        )
        .expect_err("cancelled write must not commit");

        assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
        assert!(!commit_called, "cancellation prevents commit gate");
        assert_eq!(
            fs::read(&target).expect("read preserved output"),
            b"old-complete"
        );
        assert_eq!(
            fs::read_dir(&directory.0)
                .expect("list output directory")
                .count(),
            1,
            "cancelled temporary sibling is removed"
        );
    }

    #[test]
    fn commit_gate_can_reject_after_temporary_write_without_replacing_target() {
        let directory = TempDir::new();
        let target = directory.0.join("export.gif");
        fs::write(&target, b"old-complete").expect("create prior output");

        let error = write_atomic_cancellable(&target, b"new-complete", || false, || false)
            .expect_err("rejected commit gate must not rename output");

        assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
        assert_eq!(
            fs::read(&target).expect("read preserved output"),
            b"old-complete"
        );
        assert_eq!(
            fs::read_dir(&directory.0)
                .expect("list output directory")
                .count(),
            1,
            "rejected temporary sibling is removed"
        );
    }
}
