//! The staged copy to the target's folder, and the `sync` / `verify` / `copy` progress values.

use super::beats::LockBeat;
use super::landing::durable_sync;
use super::rio::{RemuxIo, RemuxTiming};
use super::verify::watch_worker;
use crate::engine_halt::EngineHalt;
use crate::sink::Sink;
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
    match dst {
        #[cfg(target_os = "linux")]
        StagedDst::File(file) => copy_kernel(src, file, copied, quit),
        #[cfg(not(target_os = "linux"))]
        StagedDst::File(file) => copy_buffered(src, file, copied, quit),
        StagedDst::Writer(w) => copy_buffered(src, &mut **w, copied, quit),
    }
}

// File to file in the kernel (std's `io::copy` uses `copy_file_range`, falling back to
// sendfile or a buffer itself), no userspace copy; same progress and stop checks per chunk.
#[cfg(target_os = "linux")]
fn copy_kernel(
    src: &mut std::fs::File,
    dst: &mut std::fs::File,
    copied: &AtomicU64,
    quit: &AtomicBool,
) -> io::Result<u64> {
    let mut done = 0u64;
    loop {
        if quit.load(Ordering::Relaxed) {
            return Err(libfreemkv::Error::Halted.into());
        }
        let n = io::copy(&mut Read::take(&mut *src, COPY_CHUNK as u64), &mut *dst)?;
        if n == 0 {
            return Ok(done);
        }
        done += n;
        copied.store(done, Ordering::Relaxed);
    }
}

// The portable loop, through a buffer.
fn copy_buffered(
    src: &mut std::fs::File,
    dst: &mut dyn Write,
    copied: &AtomicU64,
    quit: &AtomicBool,
) -> io::Result<u64> {
    let mut buf = vec![0u8; COPY_CHUNK];
    let mut done = 0u64;
    loop {
        if quit.load(Ordering::Relaxed) {
            return Err(libfreemkv::Error::Halted.into());
        }
        let n = src.read(&mut buf)?;
        if n == 0 {
            break;
        }
        dst.write_all(&buf[..n])?;
        done += n as u64;
        copied.store(done, Ordering::Relaxed);
    }
    dst.flush()?;
    Ok(done)
}

// A `Sink::progress` of `pass` (§4.4 "`Progress.pass` values are stable keys").
pub(super) fn activity(
    pass: &'static str,
    bytes_done: u64,
    bytes_total: u64,
) -> crate::sink::Progress {
    crate::sink::Progress {
        pass: std::borrow::Cow::Borrowed(pass),
        bytes_done,
        bytes_total,
        ..Default::default()
    }
}

// The estimator of one `sync`, `verify` or `copy` pass.
pub(super) fn file_speed() -> crate::SpeedEstimator {
    let mut speed = crate::SpeedEstimator::new();
    speed.set_between_files(true);
    speed
}

// [`activity`] with the speed and time left derived by `speed`.
pub(super) fn rated(
    speed: &mut crate::SpeedEstimator,
    pass: &'static str,
    done: u64,
    total: u64,
) -> crate::sink::Progress {
    let (speed_bps, eta_secs) = speed.sample(done, total);
    crate::sink::Progress {
        speed_bps,
        eta_secs,
        ..activity(pass, done, total)
    }
}
