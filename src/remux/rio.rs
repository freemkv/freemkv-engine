//! The remux path's file primitives and waits, a seam so tests can slow or stall them.

use super::landing::file_id;
use libfreemkv::Halt;
use std::io::{self, Read, Seek};
use std::path::Path;
use std::time::Duration;

/// The remux path's waits, production values by default; a parameter so tests scale time.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RemuxTiming {
    /// T30: §3.1 "60 s with no bytes read (HR1)".
    pub(crate) verify_stall: Duration,
    /// §4.4: "rate-limited to one call per 250 ms".
    pub(crate) activity_every: Duration,
    /// How often real sync/verify progress refreshes the file's mtime for a lock waiter (T10).
    pub(crate) lock_beat: Duration,
    /// How long a return waits for the cleanup, which goes on without it.
    pub(crate) cleanup_wait: Duration,
}

impl Default for RemuxTiming {
    fn default() -> Self {
        Self {
            verify_stall: Duration::from_secs(60),
            activity_every: Duration::from_millis(250),
            lock_beat: libfreemkv::io::artifact_lock::ARTIFACT_LOCK_WINDOW / 10,
            cleanup_wait: Duration::from_secs(5),
        }
    }
}

/// A reader verify can hand to its worker thread.
pub(crate) trait ReadSeek: Read + Seek + Send {}
impl<T: Read + Seek + Send> ReadSeek for T {}

/// The file primitives of the remux path; a seam so a test can slow or stall them. The
/// defaults are production's.
pub(crate) trait RemuxIo: Sync {
    /// Make `file` durable: stall-based, `halt`-aware, reporting `(bytes_done, total)`.
    // T12b (§3.1): "routes both through `io::durable_sync_file` (§4.5): halt- and
    // `should_cancel`-aware, stall-based, and reporting Sink `"sync"` progress".
    fn sync(
        &self,
        file: &std::fs::File,
        halt: &Halt,
        on_progress: &mut dyn FnMut(u64, u64),
    ) -> io::Result<()> {
        libfreemkv::io::durable_sync_file(file, Some(halt), on_progress)
    }
    /// Open `path` for the verify reads.
    fn open_read(&self, path: &Path) -> io::Result<Box<dyn ReadSeek>> {
        Ok(Box::new(std::fs::File::open(path)?))
    }
    fn timing(&self) -> RemuxTiming {
        RemuxTiming::default()
    }
    /// How the landing's cleanup removes a file; a test seam for a mount that hangs.
    fn remover(&self) -> fn(&Path) -> io::Result<()> {
        |path| std::fs::remove_file(path)
    }
    /// How the durable sync opens the file; a test seam for a share that hangs. Read-write:
    /// Windows' FlushFileBuffers needs a handle with GENERIC_WRITE.
    fn opener(&self) -> fn(&Path) -> io::Result<std::fs::File> {
        |path| {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
        }
    }
    /// How a beat bumps the mtime of the file it works on; a test seam for a share that hangs.
    fn toucher(&self) -> fn(&std::fs::File) {
        |file| {
            let _ = file.set_modified(std::time::SystemTime::now());
        }
    }
    /// Move `landing` to `target` only if `target` is absent.
    fn publish(&self, landing: &Path, target: &Path) -> io::Result<()> {
        libfreemkv::io::publish::no_replace(landing, target)
    }
    /// Move `landing` to `target`, replacing it.
    fn replace(&self, landing: &Path, target: &Path) -> io::Result<()> {
        std::fs::rename(landing, target)
    }
    /// The identity of the file at `path`; a test seam for an unreadable identity.
    fn file_id(&self, path: &Path) -> Option<(u64, u64)> {
        file_id(path)
    }
    /// Move an unpublished `landing` over the placeholder this remux reserved at `name`.
    fn keep(&self, landing: &Path, name: &Path) -> io::Result<()> {
        std::fs::rename(landing, name)
    }
}

/// The production primitives.
pub(crate) struct OsRemuxIo;

impl RemuxIo for OsRemuxIo {}
