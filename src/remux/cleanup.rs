//! Removing partial files and deleting locks on every exit, and calls on a slow share that
//! a Stop can leave.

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

// Every exit of a landing, a panic included: the files not published are removed, then the
// locks are deleted while held (§4.2). On a worker, so a hung mount costs the caller `wait`
// at most; a lock stays held until the removals it covers end.
pub(super) struct Cleanup {
    pub(super) partials: Vec<PathBuf>,
    pub(super) locks: Vec<ArtifactLock>,
    pub(super) remove: fn(&Path) -> io::Result<()>,
    pub(super) wait: Duration,
    // A removal a Stop left running, and its file: waited for before that file's own removal.
    pub(super) busy: Option<Busy>,
}

// A file, and a channel that closes once its removal has ended.
type Busy = (PathBuf, std::sync::mpsc::Receiver<()>);

impl Cleanup {
    pub(super) fn disarm(&mut self, published: &Path) {
        self.partials.retain(|p| p != published);
    }
}

// What the cleanup worker takes: the files to remove, the locks to delete after them, and a
// removal still running.
type Work = (Vec<PathBuf>, Vec<ArtifactLock>, Option<Busy>);

fn delete_lock(lock: ArtifactLock) {
    if let Err(e) = lock.delete() {
        tracing::warn!(target: "freemkv::engine", "could not delete the artifact lock: {e}");
    }
}

fn clean((partials, mut locks, mut busy): Work, remove: fn(&Path) -> io::Result<()>) {
    for p in partials {
        if let Some((_, ended)) = busy.take_if(|(path, _)| *path == p) {
            let _ = ended.recv();
        }
        match remove(&p) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => tracing::warn!(
                target: "freemkv::engine",
                path = %p.display(),
                "could not remove a partial file: {e}"
            ),
            _ => {}
        }
        // The stage's lock goes with the stage: removing the next file may hang on its share.
        let own = libfreemkv::io::artifact_lock::lock_path(&p);
        if let Some(i) = locks.iter().position(|l| l.path() == own) {
            delete_lock(locks.remove(i));
        }
    }
    locks.into_iter().for_each(delete_lock);
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        let work = (
            std::mem::take(&mut self.partials),
            std::mem::take(&mut self.locks),
            self.busy.take(),
        );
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
