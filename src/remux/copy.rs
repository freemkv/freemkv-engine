//! The staged copy to the target's folder.

use super::beats::LockBeat;
use super::landing::durable_sync;
use super::rio::{RemuxIo, RemuxTiming};
use super::verify::watch_worker;
use crate::engine_halt::EngineHalt;
use crate::sink::Sink;
use crate::speed::{file_speed, rated};
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

// The staged copy on a worker, waited on as verify is: Stop within a slice, and
// `TimedOut { op: "copy" }` after `copy_stall` with no bytes written (§3.1 HR1).
pub(super) fn copy_staged(
    source: &Path,
    destination: &Path,
    halt: &EngineHalt<'_>,
    sink: &dyn Sink,
    rio: &dyn RemuxIo,
    timing: RemuxTiming,
) -> io::Result<()> {
    let mut src = std::fs::File::open(source)?;
    let total = src.metadata()?.len();
    let mut dst = match rio.create_new_file(destination)? {
        Some(file) => StagedDst::File(file),
        None => StagedDst::Writer(rio.create_new(destination)?),
    };
    let copied = Arc::new(AtomicU64::new(0));
    let quit = Arc::new(AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel();
    let (count, stop) = (copied.clone(), quit.clone());
    std::thread::Builder::new()
        .name("freemkv-remux-copy".into())
        .stack_size(crate::run::SMALL_STACK)
        .spawn(move || {
            let result = copy_all(&mut src, &mut dst, &count, &stop);
            // Sent before the close, which may flush for minutes: the sync below waits on that.
            let _ = tx.send(result);
            drop((src, dst));
        })?;
    let speed = std::cell::RefCell::new(file_speed());
    let report = |done: u64| rated(&mut speed.borrow_mut(), "copy", done, total);
    let beat = LockBeat::new(None, timing.lock_beat, rio.toucher());
    let watched = watch_worker(
        &rx,
        &copied,
        "copy",
        timing.copy_stall,
        halt,
        sink,
        timing,
        beat,
        &report,
    );
    // A leaked worker holds both files until its write returns: empty the local stage so its
    // blocks free now (never the NAS side, which may be the hung mount).
    if watched.is_err() {
        quit.store(true, Ordering::Relaxed);
        if let Ok(f) = std::fs::OpenOptions::new().write(true).open(source) {
            let _ = f.set_len(0);
        }
    }
    let done = watched??;
    let want = total;
    if done != want {
        return Err(libfreemkv::Error::StagedCopySizeMismatch { have: done, want }.into());
    }
    durable_sync(rio, destination, halt, sink, timing)?;
    let have = std::fs::metadata(destination)?.len();
    if have != want {
        return Err(libfreemkv::Error::StagedCopySizeMismatch { have, want }.into());
    }
    Ok(())
}

// Where the staged copy writes: a plain file (kernel copy on Linux) or any writer.
pub(super) enum StagedDst {
    File(std::fs::File),
    Writer(Box<dyn Write + Send>),
}

// Bytes per copy call: progress and `quit` are checked between calls. The stall watchdog sees
// only that progress, so this over `copy_stall` is the slowest copy it lets live (17 KB/s).
const COPY_CHUNK: usize = 1 << 20;

// The copy worker; `copied` is its progress, `quit` set once the caller gave up.
pub(super) fn copy_all(
    src: &mut std::fs::File,
    dst: &mut StagedDst,
    copied: &AtomicU64,
    quit: &AtomicBool,
) -> io::Result<u64> {
    // File to file in the kernel (std's `io::copy` uses `copy_file_range`, falling back to
    // sendfile or a buffer itself), no userspace copy.
    #[cfg(target_os = "linux")]
    if let StagedDst::File(file) = dst {
        return copy_chunks(copied, quit, || {
            io::copy(&mut Read::take(&mut *src, COPY_CHUNK as u64), &mut *file)
        });
    }
    // The portable way, through a buffer.
    let dst: &mut dyn Write = match dst {
        StagedDst::File(file) => file,
        StagedDst::Writer(w) => &mut **w,
    };
    let mut buf = vec![0u8; COPY_CHUNK];
    let done = copy_chunks(copied, quit, || {
        let n = src.read(&mut buf)?;
        dst.write_all(&buf[..n])?;
        Ok(n as u64)
    })?;
    dst.flush()?;
    Ok(done)
}

// Calls `copy_one` until it copies nothing, with the progress and stop checks between calls.
fn copy_chunks(
    copied: &AtomicU64,
    quit: &AtomicBool,
    mut copy_one: impl FnMut() -> io::Result<u64>,
) -> io::Result<u64> {
    let mut done = 0u64;
    loop {
        if quit.load(Ordering::Relaxed) {
            return Err(libfreemkv::Error::Halted.into());
        }
        let n = copy_one()?;
        if n == 0 {
            return Ok(done);
        }
        done += n;
        copied.store(done, Ordering::Relaxed);
    }
}
