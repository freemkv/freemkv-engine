//! Checking a muxed MKV (tracks and runtime), with the reads watched for a Stop or a stall.

use super::beats::{Activity, LockBeat};
use super::rio::{RemuxIo, RemuxTiming};
use crate::engine_halt::EngineHalt;
use crate::sink::Sink;
use crate::speed::{file_speed, rated};
use libfreemkv::RemuxVerifyKind;
use libfreemkv::halt::{Stall, StallTimer, WAIT_SLICE};
use std::io::{self, Read, Seek};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

// A muxed runtime may differ from the title's by this much (whichever is larger).
const RUNTIME_SLACK_SECS: f64 = 10.0;
const RUNTIME_SLACK_FRACTION: f64 = 0.02;

/// Check an MKV written for `title`: non-empty, at least one track, and a
/// runtime within max(10 s, 2 %) of `title.duration_secs` (skipped when the
/// title declares none). The runtime is the last Cues entry — the writer keeps
/// a title's declared Duration in the header, so only the Cues reflect what was
/// muxed; a file without Cues falls back to the header Duration.
pub fn verify_mkv(path: &Path, title: &libfreemkv::DiscTitle) -> io::Result<libfreemkv::MkvProbe> {
    nonempty_len(path)?;
    let file = io::BufReader::new(std::fs::File::open(path)?);
    check_probe(path, title, libfreemkv::probe_mkv_with_cues(file)?)
}

// The file's length; an empty file fails verify.
fn nonempty_len(path: &Path) -> io::Result<u64> {
    match std::fs::metadata(path)?.len() {
        0 => Err(verify_failed(path, RemuxVerifyKind::Empty)),
        len => Ok(len),
    }
}

pub(super) fn check_probe(
    path: &Path,
    title: &libfreemkv::DiscTitle,
    probe: libfreemkv::MkvProbe,
) -> io::Result<libfreemkv::MkvProbe> {
    if probe.tracks.is_empty() {
        return Err(verify_failed(path, RemuxVerifyKind::NoTracks));
    }
    let expected = title.duration_secs;
    if expected.is_finite() && expected > 0.0 {
        // A non-finite runtime is no usable runtime.
        let Some(runtime) = muxed_runtime(&probe).filter(|r| r.is_finite()) else {
            return Err(verify_failed(path, RemuxVerifyKind::NoRuntime));
        };
        let slack = RUNTIME_SLACK_SECS.max(expected * RUNTIME_SLACK_FRACTION);
        if (runtime - expected).abs() > slack {
            let kind = RemuxVerifyKind::RuntimeMismatch {
                have_secs: runtime,
                want_secs: expected,
            };
            return Err(verify_failed(path, kind));
        }
    }
    Ok(probe)
}

fn muxed_runtime(probe: &libfreemkv::MkvProbe) -> Option<f64> {
    probe.last_cue_secs.or(probe.duration_secs)
}

// The runtime a verify found, also when that runtime is why it failed.
pub(super) fn verified_runtime(verified: &io::Result<libfreemkv::MkvProbe>) -> Option<f64> {
    use libfreemkv::Error::RemuxVerifyFailed;
    match verified {
        Ok(probe) => muxed_runtime(probe),
        Err(e) => match e.get_ref()?.downcast_ref::<libfreemkv::Error>()? {
            RemuxVerifyFailed {
                kind: RemuxVerifyKind::RuntimeMismatch { have_secs, .. },
                ..
            } => Some(*have_secs),
            _ => None,
        },
    }
}

fn verify_failed(path: &Path, kind: RemuxVerifyKind) -> io::Error {
    let path = path.display().to_string();
    libfreemkv::Error::RemuxVerifyFailed { kind, path }.into()
}

// Counts the bytes each read returns; seeks count nothing (§4.5, the counting reader).
struct Counting<R> {
    inner: R,
    read: Arc<AtomicU64>,
}

impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

impl<R: Seek> Seek for Counting<R> {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

// [`verify_mkv`] with its reads on a worker the caller waits on halt-aware: T30 (§4.5),
// "60 s with no bytes read → `TimedOut { op: "verify" }` (E9073)"; a cancel leaks the worker.
pub(super) fn verify_watched(
    path: &Path,
    title: &libfreemkv::DiscTitle,
    halt: &EngineHalt<'_>,
    sink: &dyn Sink,
    rio: &dyn RemuxIo,
    timing: RemuxTiming,
) -> io::Result<libfreemkv::MkvProbe> {
    let total = nonempty_len(path)?;
    let read = Arc::new(AtomicU64::new(0));
    let reader = Counting {
        inner: io::BufReader::new(rio.open_read(path)?),
        read: read.clone(),
    };
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("freemkv-remux-verify".into())
        .spawn(move || {
            let _ = tx.send(libfreemkv::probe_mkv_with_cues(reader));
        })?;
    let beat_file = std::fs::OpenOptions::new().write(true).open(path).ok();
    let beat = LockBeat::new(beat_file, timing.lock_beat, rio.toucher());
    let speed = std::cell::RefCell::new(file_speed());
    // The probe reads the header and the index only, never `total` bytes: no time left.
    let report = |done: u64| crate::sink::Progress {
        eta_secs: None,
        ..rated(&mut speed.borrow_mut(), "verify", done, total)
    };
    let probe = watch_worker(
        &rx,
        &read,
        "verify",
        timing.verify_stall,
        halt,
        sink,
        timing,
        beat,
        &report,
    )?;
    check_probe(path, title, probe?)
}

// Waits halt-aware on a worker whose forward progress is the byte count `moved`, reported
// through `report` and `beat`: `Halted` on a cancel, `TimedOut { op }` after `stall` with no
// progress. Either return leaks the worker.
#[allow(clippy::too_many_arguments)]
pub(super) fn watch_worker<T>(
    rx: &std::sync::mpsc::Receiver<T>,
    moved: &AtomicU64,
    op: &'static str,
    stall: Duration,
    halt: &EngineHalt<'_>,
    sink: &dyn Sink,
    timing: RemuxTiming,
    mut beat: LockBeat,
    report: &dyn Fn(u64) -> crate::sink::Progress,
) -> io::Result<T> {
    let progress = libfreemkv::halt::Liveness::new();
    let mut timer = StallTimer::new(stall, &progress);
    let (mut every, mut seen) = (Activity::new(timing.activity_every), 0);
    loop {
        let done = rx.recv_timeout(WAIT_SLICE);
        let now = moved.load(Ordering::Relaxed);
        if now > seen {
            seen = now;
            progress.bump();
            beat.progressed();
        }
        if every.due(now, done.is_ok()) {
            sink.progress(&report(now));
        }
        match done {
            Ok(result) => {
                beat.stop(halt);
                return Ok(result);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err(libfreemkv::Error::WorkerLost { op }.into());
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
        if halt.is_cancelled() {
            return Err(libfreemkv::Error::Halted.into());
        }
        if timer.poll(&progress) == Stall::Expired {
            return Err(libfreemkv::Error::TimedOut { op }.into());
        }
    }
}
