//! Stop design v5 §5.4 engine tests ET2-ET6 and ET18: the `_with` entries observe the op
//! token directly, through every read, pause and pass boundary.
//! Per spec; do not change without a spec citation proving otherwise.

mod common;

#[path = "common/disc.rs"]
mod disc;

use disc::blank_disc;
use freemkv_engine::error::{Error, Result};
use freemkv_engine::test_api::{CopyOptions, PatchOptions, SweepOptions};
use freemkv_engine::{Disc, DiscFormat, SectorSource};
use freemkv_engine::{Halt, Job, Mapfile, MultipassOpts, NoopSink, SectorStatus, mapfile_path_for};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

const SECTOR: usize = 2048;

fn disc(sectors: u32) -> Disc {
    Disc {
        volume_id: String::new(),
        format: DiscFormat::BluRay,
        ..blank_disc(sectors)
    }
}

// SPC-4 sense key 4h HARDWARE ERROR: the firmware-wedge family the 30 s pause follows;
// 3h MEDIUM ERROR: plain damage the patch handlers keep re-reading.
fn read_error(lba: u32, sense_key: u8) -> Error {
    Error::DiscRead {
        sector: lba as u64,
        status: Some(2),
        sense: Some(freemkv_engine::ScsiSense {
            sense_key,
            asc: 0x44,
            ascq: 0x00,
        }),
    }
}

// Zeros everywhere but `bad` (a hardware error); counts reads, reads after `after` is set,
// and runs `hook` with the read's LBA first.
struct Script {
    cap: u32,
    bad: std::ops::Range<u32>,
    reads: Arc<AtomicU64>,
    after: Arc<AtomicBool>,
    late: Arc<AtomicU64>,
    hook: Box<dyn FnMut(u32, u16) + Send>,
    sense_key: u8,
}

impl Script {
    fn new(cap: u32, bad: std::ops::Range<u32>) -> Self {
        Self {
            cap,
            bad,
            reads: Arc::default(),
            after: Arc::default(),
            late: Arc::default(),
            hook: Box::new(|_, _| {}),
            sense_key: freemkv_engine::scsi::SENSE_KEY_HARDWARE_ERROR,
        }
    }
}

impl SectorSource for Script {
    fn read_sectors(&mut self, lba: u32, count: u16, buf: &mut [u8], _r: bool) -> Result<usize> {
        if self.after.load(Ordering::SeqCst) {
            self.late.fetch_add(1, Ordering::SeqCst);
        }
        self.reads.fetch_add(1, Ordering::SeqCst);
        (self.hook)(lba, count);
        if (lba..lba + count as u32).any(|l| self.bad.contains(&l)) {
            return Err(read_error(lba, self.sense_key));
        }
        let n = count as usize * SECTOR;
        buf[..n].fill(0);
        Ok(n)
    }
    fn capacity_sectors(&self) -> u32 {
        self.cap
    }
}

fn skip_on_error() -> SweepOptions<'static> {
    SweepOptions {
        skip_on_error: true,
        ..Default::default()
    }
}

// Cancel `op` from another thread after `after`; the thread returns when it cancelled.
fn cancel_later(op: &Halt, after: Duration) -> std::thread::JoinHandle<Instant> {
    let op = op.clone();
    std::thread::spawn(move || {
        std::thread::sleep(after);
        let at = Instant::now();
        op.cancel();
        at
    })
}

// How long the run took to end after `stopper` cancelled it, measured from the cancel
// itself so a late-starting canceller thread cannot fail the bound.
fn after_cancel(stopper: std::thread::JoinHandle<Instant>, landed: Instant) -> Duration {
    landed.saturating_duration_since(stopper.join().unwrap())
}

// §5.0 (B): "Tests assert **≤ 1 s** wall beyond the injected in-flight time."
const STOP_LATENCY: Duration = Duration::from_secs(1);

// ET2 `default_copy_options_sleep_is_cancellable` — §4.2: "`sleep_secs_or_halt`'s `None`
// arm … is deleted. This fixes the CLI-reachable 30 s uninterruptible sleep".
#[test]
fn default_copy_options_sleep_is_cancellable() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    let mut reader = Script::new(64, 0..64);
    let op = Halt::new();
    let opts = CopyOptions {
        multipass: true,
        ..Default::default()
    };
    let delay = Duration::from_millis(300);
    let stopper = cancel_later(&op, delay);
    let out = freemkv_engine::test_api::copy_with(&op, &disc(64), &mut reader, &iso, &opts);
    let took = after_cancel(stopper, Instant::now());
    assert!(
        took < STOP_LATENCY,
        "a Stop during the 30 s wedge pause took {took:?}"
    );
    assert!(out.is_stopped(), "{out:?}");
}

// ET3 `no_raw_halt_loads_in_production` — §4.2: "Every raw halt load becomes
// `EngineHalt::is_cancelled()`". `EngineHalt` itself and the one patch latch load are exempt.
#[test]
fn no_raw_halt_loads_in_production() {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let files = common::rs_files(&src);
    let test_only = test_only_modules(&files);
    let (mut hits, mut used) = (Vec::new(), [false; NOT_A_HALT.len()]);
    let mut latch_used = false;
    for path in &files {
        let rel = path
            .strip_prefix(&src)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        if HALT_EXEMPT.contains(&rel.as_str()) || test_only.contains(path) {
            continue;
        }
        let text = std::fs::read_to_string(path).unwrap();
        for (line, receiver) in atomic_loads(&text) {
            let entry = (rel.as_str(), receiver.as_str());
            if entry == HALT_LATCH {
                latch_used = true;
                continue;
            }
            match NOT_A_HALT.iter().position(|e| *e == entry) {
                Some(i) => used[i] = true,
                None => hits.push(format!("{rel}:{line}: {receiver}.load(")),
            }
        }
    }
    assert!(
        hits.is_empty(),
        "raw atomic loads: poll EngineHalt::is_cancelled, or list a non-halt load in \
         NOT_A_HALT:\n{}",
        hits.join("\n")
    );
    assert!(latch_used, "HALT_LATCH {HALT_LATCH:?} matches no load");
    let stale: Vec<_> = NOT_A_HALT.iter().zip(used).filter(|(_, u)| !u).collect();
    assert!(
        stale.is_empty(),
        "NOT_A_HALT entries no load matches: {stale:?}"
    );
}

// `EngineHalt` itself (§4.2) reads the raw flag by design.
const HALT_EXEMPT: [&str; 1] = ["engine_halt.rs"];

// The patch latch (`latched`), the one other raw halt load, as (file, receiver).
const HALT_LATCH: (&str, &str) = ("recovery/section_recover.rs", "h");

// Production atomic loads that are not a halt, as (file, receiver); list a new one here.
const NOT_A_HALT: [(&str, &str); 32] = [
    ("run.rs", "done"),
    // Tells the extraction progress watcher that the work has ended.
    ("run.rs", "over"),
    ("rip_titles.rs", "watcher_done"),
    ("keys/rip.rs", "help"),
    ("remux/verify.rs", "moved"),
    ("recovery/mapfile.rs", "disowned"),
    // The mux write-progress counters a watcher drains, not cancellation flags.
    ("rip_titles.rs", "bytes"),
    ("rip_titles.rs", "total"),
    // Losses and progress of a conversion, for its report.
    ("ctx.rs", "read_skips"),
    ("ctx.rs", "bytes_lost"),
    ("ctx.rs", "sectors_blanked"),
    ("ctx.rs", "resync_dropped"),
    ("mux/driver.rs", "bytes"),
    ("mux/driver.rs", "queued"),
    ("mux/pipelined_stream.rs", "l"),
    ("sector/deferred.rs", "sectors"),
    ("sector/read_stage.rs", "skips"),
    ("sector/read_stage.rs", "bytes"),
    // The state of a writer, its thread and its storage.
    ("io/flush.rs", "durable"),
    ("io/flush.rs", "total"),
    ("io/flush.rs", "closing"),
    ("io/flush.rs", "gave_up"),
    ("io/flush.rs", "write_stopped"),
    ("io/flush.rs", "slow"),
    ("io/flush.rs", "0"),
    ("io/pipeline.rs", "state"),
    ("io/pipeline.rs", "state_consumer"),
    ("io/pipeline.rs", "failed"),
    ("io/writeback/linux.rs", "late"),
    ("mux/driver.rs", "abandoned"),
    ("mux/driver.rs", "complete"),
    // Names the reason when a read of stdin has ended.
    ("mux/stdio.rs", "s"),
];

fn module(line: &str) -> Option<&str> {
    let line = line.strip_prefix("pub(crate) ").unwrap_or(line);
    line.strip_prefix("mod ").and_then(|m| m.strip_suffix(';'))
}

// Files of the modules declared `#[cfg(test)] mod name;` anywhere under `src/`, and of those that
// such a file declares, which comes after its parent in `files`.
fn test_only_modules(files: &[std::path::PathBuf]) -> Vec<std::path::PathBuf> {
    let mut out: Vec<std::path::PathBuf> = Vec::new();
    for path in files {
        let stem = path.file_stem().unwrap().to_string_lossy();
        let dir = path.parent().unwrap();
        let base = match stem.as_ref() {
            "mod" | "lib" | "main" => dir.to_path_buf(),
            s => dir.join(s),
        };
        let text = std::fs::read_to_string(path).unwrap();
        let lines: Vec<&str> = text.lines().map(str::trim).collect();
        let test_only = out.contains(path);
        for (i, line) in lines.iter().enumerate() {
            if let Some(name) = module(line).filter(|_| test_only) {
                out.push(base.join(format!("{name}.rs")));
            }
            if *line != "#[cfg(test)]" {
                continue;
            }
            let next = lines.get(i + 1).copied().unwrap_or("");
            // `#[path = "x_tests.rs"]` side files resolve against this file's directory.
            let side = next
                .strip_prefix("#[path = \"")
                .and_then(|p| p.strip_suffix("\"]"));
            match (side, module(next)) {
                (Some(file), _) if lines.get(i + 2).copied().and_then(module).is_some() => {
                    out.push(dir.join(file));
                }
                (None, Some(name)) => {
                    out.push(base.join(format!("{name}.rs")));
                    out.push(base.join(name).join("mod.rs"));
                }
                _ => {}
            }
        }
    }
    out
}

// (1-based line, receiver) of every `.load(` outside `#[cfg(test)]` items and `//` comments;
// a `.load(` that opens its line takes the receiver ending the code line above.
fn atomic_loads(text: &str) -> Vec<(usize, String)> {
    let ident = |s: &str| {
        let t = s.trim_end();
        let head = t.trim_end_matches(|c: char| c.is_alphanumeric() || c == '_');
        t[head.len()..].to_string()
    };
    let (mut out, mut prev) = (Vec::new(), "");
    for (i, line) in production_lines(text) {
        let code = line.split("//").next().unwrap_or("");
        for (at, _) in code.match_indices(".load(") {
            let before = &code[..at];
            let receiver = if before.trim().is_empty() {
                ident(prev)
            } else {
                ident(before)
            };
            out.push((i + 1, receiver));
        }
        if !code.trim().is_empty() {
            prev = code;
        }
    }
    out
}

// The guard sees a load on any flag name and one split across lines; skips tests, comments.
#[test]
fn the_halt_guard_sees_any_flag_and_split_loads() {
    let text = "fn f() {
    if stop.load(Ordering::Relaxed) {}
    let x = self
        .flag
        .load(Ordering::SeqCst);
    // halt.load(Ordering::SeqCst)
}
#[cfg(test)]
mod tests {
    fn g() { halt.load(Ordering::SeqCst); }
}
";
    let found = atomic_loads(text);
    assert_eq!(found, [(2, "stop".to_string()), (5, "flag".to_string())]);
}

// The file's lines outside every `#[cfg(test)]` item (skipped by brace depth).
fn production_lines(text: &str) -> Vec<(usize, &str)> {
    let (mut out, mut skip, mut depth, mut armed) = (Vec::new(), false, 0i32, false);
    let mut in_str = false;
    for (i, line) in text.lines().enumerate() {
        let (opens, closes) = braces(line, &mut in_str);
        if !skip && line.trim_start().starts_with("#[cfg(test)]") {
            (skip, armed, depth) = (true, false, 0);
            continue;
        }
        if !skip {
            out.push((i, line));
            continue;
        }
        depth += opens - closes;
        armed |= opens > 0;
        if (armed && depth <= 0) || (!armed && line.trim_end().ends_with(';')) {
            skip = false;
        }
    }
    out
}

// `{` and `}` in code only: not in "strings" (which may span lines), 'c' chars or comments.
fn braces(line: &str, in_str: &mut bool) -> (i32, i32) {
    let (mut opens, mut closes) = (0, 0);
    let mut it = line.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\\' if *in_str => {
                it.next();
            }
            '"' => *in_str = !*in_str,
            _ if *in_str => {}
            '/' if it.peek() == Some(&'/') => break,
            '\'' => {
                let rest: String = it.clone().take(3).collect();
                if rest.starts_with('\\') {
                    it.nth(2);
                } else if rest.chars().nth(1) == Some('\'') {
                    it.nth(1);
                }
            }
            '{' => opens += 1,
            '}' => closes += 1,
            _ => {}
        }
    }
    (opens, closes)
}

// The mapfile parses, its ranges tile the whole disc, and it keeps `good` sectors Finished:
// a Stop neither resets nor loses the recorded state (§5.4 ET4 "Asserts").
fn mapfile_is_sane(iso: &std::path::Path, sectors: u32, good: std::ops::RangeInclusive<u32>) {
    let map = Mapfile::load(&mapfile_path_for(iso)).expect("the mapfile parses");
    let total = sectors as u64 * SECTOR as u64;
    assert_eq!(map.total_size(), total);
    let all = [
        SectorStatus::NonTried,
        SectorStatus::NonTrimmed,
        SectorStatus::NonScraped,
        SectorStatus::Unreadable,
        SectorStatus::Finished,
    ];
    let end = map.ranges_with(&all).iter().fold(0, |at, &(pos, len)| {
        assert_eq!(pos, at, "a gap or overlap at byte {at}");
        pos + len
    });
    assert_eq!(end, total, "the ranges stop short of the disc");
    let len = std::fs::metadata(iso).map(|m| m.len()).unwrap_or(0);
    let s = map.stats();
    assert!(s.bytes_good <= len, "good {} > file {len}", s.bytes_good);
    let good_sectors = (s.bytes_good / SECTOR as u64) as u32;
    assert!(
        good.contains(&good_sectors),
        "{good_sectors} good sectors, want {good:?}"
    );
}

// ET4 `sweep_stop_at_each_phase`, case "before the first READ".
#[test]
fn sweep_stop_before_the_first_read() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    let mut reader = Script::new(256, 0..0);
    let reads = reader.reads.clone();
    let op = Halt::new();
    op.cancel();
    let out =
        freemkv_engine::test_api::sweep_with(&op, &disc(256), &mut reader, &iso, &skip_on_error());
    assert!(out.is_stopped(), "{out:?}");
    assert_eq!(reads.load(Ordering::SeqCst), 0, "no READ after a Stop");
    mapfile_is_sane(&iso, 256, 0..=0);
}

// ET4, case "mid-READ": the READ in flight completes, then no further READ is issued.
#[test]
fn sweep_stop_mid_read() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    let mut reader = Script::new(4096, 0..0);
    let (op, after, late) = (Halt::new(), reader.after.clone(), reader.late.clone());
    let hook_op = op.clone();
    reader.hook = Box::new(move |lba, _| {
        if lba >= 512 && !hook_op.is_cancelled() {
            hook_op.cancel();
            after.store(true, Ordering::SeqCst);
        }
    });
    let out =
        freemkv_engine::test_api::sweep_with(&op, &disc(4096), &mut reader, &iso, &skip_on_error());
    assert!(out.is_stopped(), "{out:?}");
    assert_eq!(late.load(Ordering::SeqCst), 0, "a READ after the Stop");
    let r = out.value().expect("a sweep returns its partial result");
    assert!(r.halted && !r.complete);
    mapfile_is_sane(&iso, 4096, 512..=4096);
}

// ET4, case "during the error pause".
#[test]
fn sweep_stop_during_the_error_pause() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    let mut reader = Script::new(256, 0..256);
    let op = Halt::new();
    let delay = Duration::from_millis(300);
    let stopper = cancel_later(&op, delay);
    let out =
        freemkv_engine::test_api::sweep_with(&op, &disc(256), &mut reader, &iso, &skip_on_error());
    let took = after_cancel(stopper, Instant::now());
    assert!(took < STOP_LATENCY, "{took:?}");
    assert!(out.is_stopped(), "{out:?}");
    mapfile_is_sane(&iso, 256, 0..=0);
}

// A swept image whose mapfile leaves sectors 64..128 NonTrimmed, for the patch cases.
fn swept_with_damage(iso: &std::path::Path) {
    let total = 256 * SECTOR as u64;
    std::fs::write(iso, vec![0u8; total as usize]).unwrap();
    let mut map = Mapfile::create(&mapfile_path_for(iso), total, "t").unwrap();
    map.record(0, total, SectorStatus::Finished).unwrap();
    let (pos, len) = (64 * SECTOR as u64, 64 * SECTOR as u64);
    map.record(pos, len, SectorStatus::NonTrimmed).unwrap();
    map.flush().unwrap();
}

fn patch_opts() -> PatchOptions<'static> {
    PatchOptions::for_patch_pass(false, None)
}

// ET5 `patch_stop_at_each_phase`, case "before the first READ".
#[test]
fn patch_stop_before_the_first_read() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    swept_with_damage(&iso);
    let mut reader = Script::new(256, 0..0);
    let reads = reader.reads.clone();
    let op = Halt::new();
    op.cancel();
    let out =
        freemkv_engine::test_api::patch_with(&op, &disc(256), &mut reader, &iso, &patch_opts());
    assert!(out.is_stopped(), "{out:?}");
    assert_eq!(reads.load(Ordering::SeqCst), 0, "no READ after a Stop");
    mapfile_is_sane(&iso, 256, 192..=192);
}

// ET5, case "mid-READ": a Stop inside a handler ends the pass, not the handler's budget.
#[test]
fn patch_stop_mid_read() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    swept_with_damage(&iso);
    let mut reader = Script::new(256, 0..0);
    let (op, after, late) = (Halt::new(), reader.after.clone(), reader.late.clone());
    let hook_op = op.clone();
    reader.hook = Box::new(move |_, _| {
        if !hook_op.is_cancelled() {
            hook_op.cancel();
            after.store(true, Ordering::SeqCst);
        }
    });
    // Held across the pass, so the clock never counts the start of an OS helper.
    let _awake = freemkv_engine::KeepAwake::acquire();
    let t0 = Instant::now();
    let out =
        freemkv_engine::test_api::patch_with(&op, &disc(256), &mut reader, &iso, &patch_opts());
    assert!(t0.elapsed() < STOP_LATENCY, "{:?}", t0.elapsed());
    assert!(out.is_stopped(), "{out:?}");
    assert_eq!(late.load(Ordering::SeqCst), 0, "a READ after the Stop");
    mapfile_is_sane(&iso, 256, 192..=256);
}

// The same Stop through `copy_with`, which dispatches a swept, damaged image to patch.
#[test]
fn copy_stop_mid_read_on_the_patch_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    swept_with_damage(&iso);
    let mut reader = Script::new(256, 0..0);
    let (op, after, late) = (Halt::new(), reader.after.clone(), reader.late.clone());
    let hook_op = op.clone();
    reader.hook = Box::new(move |_, _| {
        if !hook_op.is_cancelled() {
            hook_op.cancel();
            after.store(true, Ordering::SeqCst);
        }
    });
    let _awake = freemkv_engine::KeepAwake::acquire();
    let opts = CopyOptions {
        multipass: true,
        ..Default::default()
    };
    let out = freemkv_engine::test_api::copy_with(&op, &disc(256), &mut reader, &iso, &opts);
    assert!(out.is_stopped(), "{out:?}");
    assert_eq!(late.load(Ordering::SeqCst), 0, "a READ after the Stop");
    assert!(out.value().unwrap().halted);
    mapfile_is_sane(&iso, 256, 192..=256);
}

// ET6 `multipass_stop_between_passes`: a Stop that lands as the sweep ends runs no patch pass.
// Sectors 64..72 fail (a recovered-error sense: no 30 s zone-entry pause), so the pass has
// damage to retry and only the Stop keeps it from running.
#[test]
fn multipass_stop_between_passes() {
    const CAP: u32 = 2048;
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    let mut reader = Script::new(CAP, 64..72);
    reader.sense_key = freemkv_engine::scsi::SENSE_KEY_RECOVERED_ERROR;
    let (op, after, late) = (Halt::new(), reader.after.clone(), reader.late.clone());
    let hook_op = op.clone();
    reader.hook = Box::new(move |lba, count| {
        if lba + count as u32 >= CAP && !hook_op.is_cancelled() {
            hook_op.cancel();
            after.store(true, Ordering::SeqCst);
        }
    });
    let job = Job {
        raw: true,
        ..Job::new("iso://d.iso", "d.iso")
    };
    let opts = MultipassOpts {
        max_passes: 3,
        abort_on_lost_secs: 0,
        is_iso_output: true,
        ..Default::default()
    };
    let out = freemkv_engine::test_api::multipass_rip_with(
        &op,
        &disc(CAP),
        &mut reader,
        &iso,
        &job,
        &opts,
        &NoopSink,
    );
    assert!(out.is_stopped(), "{out:?}");
    assert_eq!(
        late.load(Ordering::SeqCst),
        0,
        "a patch pass READ after the Stop"
    );
    let r = out.value().expect("the partial result");
    assert!(r.halted && r.passes == 1, "{r:?}");
    assert!(
        r.pending_bytes > 0,
        "no damage left for a patch pass: {r:?}"
    );
}

// ET18 `remux_iso_signature_is_stable` (compile-time only) — §4.4: "`remux_iso(job: &RemuxJob, keys: &KeyParams,
// sink: &dyn Sink) -> io::Result<RemuxReport>` … **unchanged** signature and behaviour".
#[test]
fn remux_iso_signature_is_stable() {
    use freemkv_engine::{KeyParams, RemuxJob, RemuxReport, Sink};
    let legacy: fn(&RemuxJob, &KeyParams, &dyn Sink) -> std::io::Result<RemuxReport> =
        freemkv_engine::remux_iso;
    let with: fn(&RemuxJob, &KeyParams, &dyn Sink, &Halt) -> std::io::Result<RemuxReport> =
        freemkv_engine::test_api::remux_iso_with;
    let _ = (legacy, with);
}

// ET5, case "during the error pause": every READ fails slowly, so the handlers grind their
// per-handler budgets (60 s each, §3.1 "INTENTIONAL"); a Stop ends the pass, not the budget.
#[test]
fn patch_stop_during_the_error_pause() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    swept_with_damage(&iso);
    let mut reader = Script::new(256, 0..256);
    reader.sense_key = freemkv_engine::scsi::SENSE_KEY_MEDIUM_ERROR;
    // A damaged drive answers slowly: without a Stop this pass grinds for many seconds.
    reader.hook = Box::new(|_, _| std::thread::sleep(Duration::from_millis(20)));
    let op = Halt::new();
    let delay = Duration::from_millis(300);
    let stopper = cancel_later(&op, delay);
    let out =
        freemkv_engine::test_api::patch_with(&op, &disc(256), &mut reader, &iso, &patch_opts());
    let took = after_cancel(stopper, Instant::now());
    assert!(took < STOP_LATENCY, "{took:?}");
    assert!(out.is_stopped(), "{out:?}");
    mapfile_is_sane(&iso, 256, 192..=192);
}

// ET5 "(+ the latch is exempt)" — §4.2: "The patch latch is exempt": a Stop raised from the
// pass's progress events still ends it as halted.
#[test]
fn patch_latch_is_exempt() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    swept_with_damage(&iso);
    let mut reader = Script::new(256, 0..256);
    let op = Halt::new();
    let raise = op.clone();
    let stop = move |e: &freemkv_engine::event::Event<'_>| {
        if let freemkv_engine::event::Event::Pass(_) = e {
            raise.cancel();
        }
    };
    let opts = PatchOptions::for_patch_pass(false, Some(&stop));
    // Held across the pass, so the clock never counts the start of an OS helper.
    let _awake = freemkv_engine::KeepAwake::acquire();
    let t0 = Instant::now();
    let out = freemkv_engine::test_api::patch_with(&op, &disc(256), &mut reader, &iso, &opts);
    assert!(t0.elapsed() < STOP_LATENCY, "{:?}", t0.elapsed());
    let r = out.value().expect("an artifact result, not an error");
    assert!(r.halted && out.is_stopped(), "{out:?}");
    mapfile_is_sane(&iso, 256, 192..=192);
}
