//! Removing the partial file and deleting the lock on every exit, and calls on a slow share
//! that a Stop can leave.

use crate::engine_halt::EngineHalt;
use libfreemkv::halt::WAIT_SLICE;
use libfreemkv::io::ArtifactLock;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

// A call on the target's share, on a worker of its own: a slow share is waited for as long as
// it takes, and a Stop ends the wait, leaving the worker behind.
pub(super) fn on_share<T: Send + 'static>(
    halt: &EngineHalt<'_>,
    call: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    use std::sync::mpsc::RecvTimeoutError::{Disconnected, Timeout};
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("freemkv-remux-share".into())
        .stack_size(crate::run::SMALL_STACK)
        .spawn(move || {
            let _ = tx.send(call());
        })?;
    loop {
        match rx.recv_timeout(WAIT_SLICE) {
            Ok(result) => return result,
            Err(Disconnected) => {
                return Err(libfreemkv::Error::WorkerLost { op: "share" }.into());
            }
            Err(Timeout) if halt.is_cancelled() => return Err(libfreemkv::Error::Halted.into()),
            Err(Timeout) => {}
        }
    }
}

// Every exit of a landing, a panic included: the partial file is removed unless published, then
// the lock is deleted while held (§4.2). On a worker, so a hung mount costs the caller `wait`
// at most; the lock stays held until the removal it covers ends.
pub(super) struct Cleanup {
    pub(super) partial: Option<PathBuf>,
    pub(super) lock: Option<ArtifactLock>,
    pub(super) remove: fn(&Path) -> io::Result<()>,
    pub(super) wait: Duration,
}

// What the cleanup worker takes: the file to remove, and the lock to delete after it.
type Work = (Option<PathBuf>, Option<ArtifactLock>);

fn clean((partial, lock): Work, remove: fn(&Path) -> io::Result<()>) {
    if let Some(p) = partial
        && let Err(e) = remove(&p)
        && e.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(
            target: "freemkv::engine",
            path = %p.display(),
            "could not remove a partial file: {e}"
        );
    }
    if let Some(lock) = lock
        && let Err(e) = lock.delete()
    {
        tracing::warn!(target: "freemkv::engine", "could not delete the artifact lock: {e}");
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        let work = (self.partial.take(), self.lock.take());
        let (slot, remove) = (Arc::new(std::sync::Mutex::new(Some(work))), self.remove);
        // Captures only a fn pointer, so it is `Copy`: run here if no thread starts.
        let run = move |slot: &std::sync::Mutex<Option<Work>>| {
            let work = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(work) = work {
                clean(work, remove);
            }
        };
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let theirs = slot.clone();
        let spawned = std::thread::Builder::new()
            .name("freemkv-remux-cleanup".into())
            .stack_size(crate::run::SMALL_STACK)
            .spawn(move || {
                run(&theirs);
                drop(tx);
            });
        if spawned.is_err() {
            return run(&slot);
        }
        if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(self.wait) {
            tracing::warn!(
                target: "freemkv::engine",
                "the remux cleanup is still waiting on its folder"
            );
        }
    }
}
