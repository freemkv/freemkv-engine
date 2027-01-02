use super::*;
use crate::DamageSeverity::{self, Clean, Cosmetic, Moderate, Serious};
use crate::NoopSink;
use crate::SectorStatus::{Finished, NonScraped, NonTried, NonTrimmed, Unreadable};
use crate::test_api::{multipass_rip, multipass_rip_staged, multipass_rip_with};
use crate::test_fixtures::{Runs, clean, dead_bus, edit_map, heals_after, marked, plant};
use libfreemkv::{Disc, DiscTitle, Error, Halt, SectorSource};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

// ── The fixture: one rip of a small disc into a scratch image ──

/// A title whose one extent is `[start_lba, start_lba + sector_count)`, two hours long.
fn test_title(start_lba: u32, sector_count: u32) -> DiscTitle {
    DiscTitle {
        playlist: "00800.mpls".to_string(),
        playlist_id: 800,
        duration_secs: 7200.0,
        size_bytes: u64::from(sector_count) * 2048,
        extents: vec![libfreemkv::disc::Extent {
            start_lba,
            sector_count,
        }],
        ..DiscTitle::empty()
    }
}

/// `title` at the byte rate `size_bytes / duration_secs`.
fn at_rate(title: DiscTitle, size_bytes: u64, duration_secs: f64) -> DiscTitle {
    DiscTitle {
        size_bytes,
        duration_secs,
        ..title
    }
}

fn test_disc(sectors: u32, titles: Vec<DiscTitle>) -> Disc {
    Disc {
        volume_id: "TESTDISC".into(),
        format: libfreemkv::DiscFormat::BluRay,
        titles,
        ..crate::test_fixtures::blank_disc(sectors)
    }
}

/// 4096 sectors, all of them the one title's.
fn whole_disc() -> Disc {
    test_disc(4096, vec![test_title(0, 4096)])
}

fn disc_with_hash(c: char) -> Disc {
    let mut aacs = libfreemkv::test_util::aacs_state().build();
    aacs.disc_hash = c.to_string().repeat(40);
    Disc {
        aacs: Some(aacs),
        ..whole_disc()
    }
}

/// A CSS disc: a decrypting pass over it reads the UDF as it is set up.
fn css_disc() -> Disc {
    Disc {
        format: libfreemkv::DiscFormat::Dvd,
        content_format: libfreemkv::ContentFormat::DvdPs,
        encrypted: true,
        css: Some(libfreemkv::css::CssState {
            title_key: [0x11, 0x22, 0x33, 0x44, 0x55],
            crack_span: None,
        }),
        ..whole_disc()
    }
}

/// A raw job writing to `iso`.
fn raw_job(iso: &Path) -> Job {
    Job {
        raw: true,
        ..Job::new("disc:///dev/null", iso.to_string_lossy())
    }
}

/// A disc-image rip with up to `max_passes` retry passes.
fn image(max_passes: u32) -> MultipassOpts {
    MultipassOpts {
        is_iso_output: true,
        ..titles(max_passes)
    }
}

/// A title rip with up to `max_passes` retry passes, no loss tolerated.
fn titles(max_passes: u32) -> MultipassOpts {
    MultipassOpts {
        max_passes,
        ..Default::default()
    }
}

// The loss of LBA 1000 in `whole_disc` is some 35 s: an hour accepts it, so an abort under it
// comes from the fail-safe a test is about.
const GENEROUS: u64 = 3600;

/// A scratch image, and the disc and (raw) job a run writes it from.
struct Rip {
    _dir: tempfile::TempDir,
    iso: PathBuf,
    disc: Disc,
    job: Job,
    /// The token [`Rip::recover`] runs under.
    op: Halt,
}

impl Rip {
    fn of(disc: Disc) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let iso = dir.path().join("out.iso");
        Rip {
            _dir: dir,
            job: raw_job(&iso),
            iso,
            disc,
            op: Halt::new(),
        }
    }

    fn map(&self) -> PathBuf {
        self.disc.mapfile_for(&self.iso)
    }

    /// An earlier raw rip: an image of zeros, and its map.
    fn planted(self, runs: Runs<'_>) -> Self {
        let whole = (0, self.disc.capacity_sectors);
        plant(&self.disc, &self.iso, whole, Some(true), runs);
        self
    }

    fn try_rip(
        &self,
        opts: &MultipassOpts,
        mut reader: impl SectorSource,
        sink: &dyn Sink,
    ) -> crate::Result<MultipassResult> {
        multipass_rip(&self.disc, &mut reader, &self.iso, &self.job, opts, sink)
    }

    fn rip_to(
        &self,
        sink: &dyn Sink,
        opts: MultipassOpts,
        reader: impl SectorSource,
    ) -> MultipassResult {
        self.try_rip(&opts, reader, sink).expect("a result")
    }

    fn rip(&self, opts: MultipassOpts, reader: impl SectorSource) -> MultipassResult {
        self.rip_to(&NoopSink, opts, reader)
    }

    fn staged(
        &self,
        opts: MultipassOpts,
        mut reader: impl SectorSource,
        scope: Option<&[(u32, u32)]>,
    ) -> MultipassResult {
        let (disc, iso, job) = (&self.disc, &self.iso, &self.job);
        multipass_rip_staged(disc, &mut reader, iso, job, &opts, scope, &NoopSink)
            .expect("a result")
    }

    /// [`recover`] with `host`, stopped by `self.op`.
    fn recover(
        &self,
        opts: MultipassOpts,
        host: &mut dyn PassHost,
        scope: Option<&[(u32, u32)]>,
        sink: &dyn Sink,
    ) -> crate::Result<MultipassResult> {
        let halt = crate::EngineHalt::new(&self.op, None);
        self.recover_under(&halt, opts, host, scope, sink)
    }

    fn recover_under(
        &self,
        halt: &crate::EngineHalt<'_>,
        opts: MultipassOpts,
        host: &mut dyn PassHost,
        scope: Option<&[(u32, u32)]>,
        sink: &dyn Sink,
    ) -> crate::Result<MultipassResult> {
        recover(
            &self.disc, host, &self.iso, &self.job, &opts, scope, sink, halt,
        )
    }
}

fn marker_at(iso: &Path, lba: u32) -> u8 {
    std::fs::read(iso).unwrap()[lba as usize * 2048 + 4]
}

/// Turns the file at `path` into a directory, which no user can read or write as a file.
fn to_directory(path: PathBuf) -> impl Fn() + Send + Sync {
    move || {
        let _ = std::fs::remove_file(&path);
        std::fs::create_dir_all(&path).expect("sabotage: file -> directory");
    }
}

// ── Readers ──

/// 4096 sectors of which LBA 1000 never reads.
fn never_heals() -> impl SectorSource {
    marked(4096, 0, heals_after(1000, u32::MAX))
}

type Reads = Arc<Mutex<Vec<u32>>>;

/// 4096 marked sectors, and every LBA asked for.
fn recorded(
    marker: u8,
    mut fail: impl FnMut(u32, u16) -> Option<Error> + Send,
) -> (impl SectorSource, Reads) {
    let reads = Reads::default();
    let log = reads.clone();
    let reader = marked(4096, marker, move |lba, count| {
        log.lock().unwrap().extend(lba..lba + u32::from(count));
        fail(lba, count)
    });
    (reader, reads)
}

/// Marginal errors at LBA 4000 until the sweep reaches the end (or `swept` already), then a
/// transport fault there: the bus dies in the patch pass.
fn wedges_in_patch(mut swept: bool) -> impl SectorSource {
    let mut bad = heals_after(4000, u32::MAX);
    marked(8192, 0, move |lba, count| {
        swept |= lba + u32::from(count) >= 8192;
        let e = bad(lba, count)?;
        Some(if swept { lost_bridge(4000) } else { e })
    })
}

fn lost_bridge(lba: u32) -> Error {
    Error::DiscRead {
        sector: lba.into(),
        status: Some(libfreemkv::scsi::SCSI_STATUS_TRANSPORT_FAILURE),
        sense: None,
    }
}

// ── The front end's side ──

/// A front end around `reader`: what it does before a patch pass, each time the reader is asked
/// for, and when a transport is lost (`true`: it is back). Keeps the attempts it was asked about.
struct Host<R> {
    reader: R,
    on_reader: Box<dyn FnMut()>,
    on_patch: Vec<Box<dyn FnMut()>>,
    on_lost: Box<dyn FnMut() -> bool>,
    lost: Vec<u32>,
}

impl<R: SectorSource> Host<R> {
    fn of(reader: R) -> Self {
        Host {
            reader,
            on_reader: Box::new(|| {}),
            on_patch: Vec::new(),
            on_lost: Box::new(|| false),
            lost: Vec::new(),
        }
    }

    fn before_patch(mut self, f: impl FnMut() + 'static) -> Self {
        self.on_patch.push(Box::new(f));
        self
    }

    fn when_lost(mut self, f: impl FnMut() -> bool + 'static) -> Self {
        self.on_lost = Box::new(f);
        self
    }
}

impl<R: SectorSource> PassHost for Host<R> {
    fn reader(&mut self) -> &mut dyn SectorSource {
        (self.on_reader)();
        &mut self.reader
    }
    fn recover_transport(&mut self, attempt: u32, _e: &Error) -> bool {
        self.lost.push(attempt);
        (self.on_lost)()
    }
    fn before_patch(&mut self, _pass: u32) {
        self.on_patch.iter_mut().for_each(|f| f());
    }
}

/// LBA 1000 is bad; every read from the first patch pass on fails with `error`.
fn fails_in_patch(mut error: impl FnMut() -> Error + Send + 'static) -> Host<impl SectorSource> {
    let patching = Arc::new(AtomicBool::new(false));
    let on = patching.clone();
    let mut bad = heals_after(1000, u32::MAX);
    let reader = marked(4096, 0, move |lba, count| {
        match patching.load(Ordering::SeqCst) {
            true => Some(error()),
            false => bad(lba, count),
        }
    });
    Host::of(reader).before_patch(move || on.store(true, Ordering::SeqCst))
}

type Hook = Box<dyn Fn() + Send + Sync>;

/// Keeps what a run reports. At the first log line that contains a trigger it runs the hook, and
/// with `cancels` asks to stop from then on.
#[derive(Default)]
struct Log {
    on: Option<(&'static str, Hook)>,
    cancels: bool,
    fired: AtomicBool,
    lines: Mutex<Vec<(Level, String)>>,
    milestones: Mutex<Vec<String>>,
    /// `(good, pending)` as each pass starts.
    starts: Mutex<Vec<(u64, u64)>>,
    /// Each pass tick's main title: its size, and the bad bytes in it.
    ticks: Mutex<Vec<(Option<u64>, u64)>>,
}

impl Log {
    fn on(trigger: &'static str, hook: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            on: Some((trigger, Box::new(hook))),
            ..Self::default()
        }
    }

    fn cancelling(trigger: &'static str) -> Self {
        Self {
            cancels: true,
            ..Self::on(trigger, || {})
        }
    }

    fn did_fire(&self) -> bool {
        self.fired.load(Ordering::SeqCst)
    }

    fn logged(&self, level: Level, needle: &str) -> usize {
        let lines = self.lines.lock().unwrap();
        let hits = lines
            .iter()
            .filter(|(l, m)| *l == level && m.contains(needle));
        hits.count()
    }

    #[track_caller]
    fn assert_logged(&self, level: Level, needle: &str) {
        let lines = self.lines.lock().unwrap();
        let hit = |(l, m): &(Level, String)| *l == level && m.contains(needle);
        assert!(lines.iter().any(hit), "no {needle:?} in {lines:?}");
    }

    fn milestones(&self) -> Vec<String> {
        self.milestones.lock().unwrap().clone()
    }

    fn patch_failures(&self) -> usize {
        let failed = |m: &&String| m.starts_with("failed");
        self.milestones().iter().filter(failed).count()
    }

    /// Every tick named a main title of `size` bytes.
    #[track_caller]
    fn assert_main_title(&self, size: Option<u64>) {
        let ticks = self.ticks.lock().unwrap();
        assert!(!ticks.is_empty());
        assert!(ticks.iter().all(|t| t.0 == size), "{size:?}: {ticks:?}");
    }
}

impl Sink for Log {
    fn log(&self, level: Level, msg: &str) {
        self.lines.lock().unwrap().push((level, msg.to_string()));
        if let Some((trigger, hook)) = &self.on
            && msg.contains(trigger)
            && !self.fired.swap(true, Ordering::SeqCst)
        {
            hook();
        }
    }
    fn should_cancel(&self) -> bool {
        self.cancels && self.did_fire()
    }
    fn event(&self, e: &crate::sink::Event<'_>) {
        match e {
            crate::sink::Event::Pass(p) => {
                let tick = (p.main_title_size_bytes, p.bytes_bad_in_main_title);
                self.ticks.lock().unwrap().push(tick);
            }
            crate::sink::Event::Recovery(r) => {
                if let RecoveryEvent::PassStart { good, pending, .. } = r {
                    self.starts.lock().unwrap().push((*good, *pending));
                }
                self.milestones.lock().unwrap().push(milestone_name(r));
            }
            _ => {}
        }
    }
}

// A milestone as a short stable text, for order assertions.
fn milestone_name(e: &RecoveryEvent<'_>) -> String {
    use RecoveryEvent as R;
    match e {
        R::PassStart { pass, .. } => format!("start {pass}"),
        R::PassDone {
            pass,
            wedged,
            halted,
            ..
        } => match (wedged, halted) {
            (true, _) => format!("done {pass} wedged"),
            (_, true) => format!("done {pass} halted"),
            _ => format!("done {pass}"),
        },
        R::PatchesStart { max, .. } => format!("patches {max}"),
        R::Stopped { pass } => format!("stopped {pass}"),
        R::MapUnreadable { pass, .. } => format!("map unreadable {pass}"),
        R::Converged { pass } => format!("converged {pass}"),
        R::PatchFailed { pass, .. } => format!("failed {pass}"),
        R::NoProgress { pass, .. } => format!("no progress {pass}"),
        R::Promoted { intact, .. } => format!("promoted {intact}"),
        R::LossUnmeasured { .. } => "unmeasured".into(),
    }
}

// Every `MultipassResult` field must be listed in `USING_THE_ENGINE.md`'s §4 (the GUI
// contract), derived from the SOURCE so a new field can't repeat the omission that once hid
// `wedged`/`complete`.
#[test]
fn every_multipass_result_field_is_documented() {
    let src = include_str!("multipass.rs");
    let guide = include_str!("../USING_THE_ENGINE.md");
    let (_, body) = src
        .split_once("pub struct MultipassResult {")
        .expect("the file declares MultipassResult");
    let (body, _) = body.split_once("\n}").expect("the struct body is closed");
    let fields: Vec<&str> = body
        .lines()
        .filter_map(|l| l.trim().strip_prefix("pub "))
        .filter_map(|rest| rest.split_once(':'))
        .map(|(name, _)| name.trim())
        .collect();

    // A parser that extracts nothing must fail, not pass.
    assert!(fields.len() >= 10, "fixture check: {fields:?}");
    for expected in ["wedged", "complete", "halted"] {
        assert!(fields.contains(&expected), "fixture check: {fields:?}");
    }
    for field in fields {
        // `mp.<field>`, as the guide writes it: the bare word would let "completed" pass.
        assert!(
            guide.contains(&format!("mp.{field}")),
            "MultipassResult field {field:?} is not listed in USING_THE_ENGINE.md"
        );
    }
}

// ── The loss gate's arithmetic ──

#[test]
fn loss_aborts_zero_threshold_is_byte_exact() {
    for (case, bytes, ms, secs, aborts) in [
        ("1 lost byte at threshold 0", 1, 0.0, 0, true),
        ("no lost byte, whatever the time", 0, 12_345.0, 0, false),
        ("NaN at threshold 0 fails safe", 0, f64::NAN, 0, true),
        ("bytes of an untimed loss", 4096, f64::NAN, 0, true),
        ("999 ms under 1 s", 9_999_999, 999.0, 1, false),
        ("exactly 1 s", 0, 1000.0, 1, false),
        ("1001 ms over 1 s", 0, 1001.0, 1, true),
        ("an untimed loss under seconds", 0, f64::NAN, 30, false),
    ] {
        assert_eq!(loss_aborts(bytes, ms, secs), aborts, "{case}");
    }
}

#[test]
fn effective_abort_secs_forces_iso_to_zero() {
    assert_eq!(effective_abort_secs(true, 30), 0, "an ISO requires 100%");
    assert_eq!(effective_abort_secs(false, 30), 30, "a mux keeps its own");
    assert_eq!(effective_abort_secs(false, 0), 0);
}

// `abort_lost_ms` must never answer "0 ms lost" when loss exists but cannot be measured: 0.0
// reads as "within tolerance" and ships a damaged rip as good.
#[test]
fn abort_lost_ms_fails_safe_when_loss_cannot_be_quantified() {
    let t = at_rate(test_title(0, 100), 0, 0.0);
    let damage = [(0u64, 4096u64)];
    let ms = abort_lost_ms(false, &t, &damage, 0.0);
    assert!(ms.is_nan(), "zero-bitrate loss must be NaN, got {ms}");
    assert!(loss_aborts(abort_lost_bytes(false, &t, &damage), ms, 0));

    // A title with no extents cannot be scoped: its 0 bad bytes do not mean "clean".
    let no_extents = at_rate(DiscTitle::empty(), 1_000_000, 100.0);
    assert!(no_extents.extents.is_empty());
    let ms = abort_lost_ms(false, &no_extents, &damage, 8_250_000.0);
    assert!(ms.is_nan(), "an unscopable title with damage: {ms}");

    // ISO scope is whole-disc, so it never needs extents.
    let ms = abort_lost_ms(true, &no_extents, &damage, 8_250_000.0);
    assert!(ms > 0.0 && ms.is_finite(), "iso scope: {ms}");
}

// The other direction: no loss stays 0.0, or every clean rip aborts.
#[test]
fn abort_lost_ms_reports_zero_for_a_genuinely_clean_rip() {
    let t = test_title(0, 100);
    assert_eq!(abort_lost_ms(false, &t, &[], 0.0), 0.0, "no damage");
    assert_eq!(abort_lost_ms(true, &t, &[], 0.0), 0.0, "iso, no damage");
    let outside = [(500_000_000u64, 2048u64)];
    assert_eq!(abort_lost_ms(false, &t, &outside, 8_250_000.0), 0.0);
}

// The live gate must not answer "0 ms lost" for damage it cannot place.
#[test]
fn unmeasurable_in_title_loss_is_never_reported_as_zero() {
    let empty = DiscTitle::empty();
    let damage = [(0u64, 8192u64)];
    // Scoping alone answers the misleading zero; the gate must consult the predicate.
    assert_eq!(abort_lost_bytes(false, &empty, &damage), 0);
    let lost_ms = end_of_recovery_lost_ms(&empty, &damage);
    assert!(lost_ms.is_nan(), "gate answered {lost_ms}, not NaN");
    // The verdict reports the whole disc's bytes, since it cannot scope them.
    let v = loss_verdict(false, &[&empty], &damage, 0);
    assert_eq!(v.lost_bytes, 8192);
    assert!(v.aborts, "the perfect gate aborts on the unscoped bytes");
}

#[test]
fn loss_is_unscopable_only_for_damage_in_a_title_without_extents() {
    let (empty, t) = (DiscTitle::empty(), test_title(0, 100));
    let damage = &[(0u64, 8192u64)][..];
    for (case, iso, title, bad, unscopable) in [
        ("damage, no extents", false, &empty, damage, true),
        (
            "whole-disc scope needs no extents",
            true,
            &empty,
            damage,
            false,
        ),
        ("a clean rip, no extents", false, &empty, &[], false),
        ("a clean rip", false, &t, &[], false),
        ("damage in a placed title", false, &t, damage, false),
    ] {
        assert_eq!(loss_is_unscopable(iso, title, bad), unscopable, "{case}");
    }
    assert_eq!(abort_lost_bytes(true, &empty, damage), 8192);
}

// The title's own size/duration wins; missing metadata falls back to an estimated rate
// (never NaN), so a rip is never stopped just because a title lacks a size or duration.
#[test]
fn lost_ms_uses_the_title_rate_else_an_estimate() {
    let of = |size, secs| at_rate(DiscTitle::empty(), size, secs);
    // 4096 bytes at 10_000 B/s = 409.6 ms.
    let ms = lost_ms_in_title(&of(1_000_000, 100.0), 4096);
    assert!((ms - 409.6).abs() < 1e-6, "expected 409.6 ms, got {ms}");
    for (case, t) in [
        ("size only", of(1_000_000, 0.0)),
        ("duration only", of(0, 100.0)),
        ("neither", DiscTitle::empty()),
    ] {
        let ms = lost_ms_in_title(&t, 4096);
        assert!(ms.is_finite() && ms > 0.0, "{case}: got {ms}");
        assert_eq!(lost_ms_in_title(&t, 0), 0.0, "{case}: no damage");
    }
}

// Pins the operators: a wrong one here is a wrong abort decision.
#[test]
fn abort_lost_ms_converts_bytes_to_milliseconds_exactly() {
    let t = test_title(0, 100);
    for (case, bytes, rate, want) in [
        ("2 MB at 1 MB/s", 2_000_000, 1_000_000.0, 2_000.0),
        ("half the rate", 2_000_000, 500_000.0, 4_000.0),
        ("twice the bytes", 4_000_000, 1_000_000.0, 4_000.0),
    ] {
        // Whole-disc scope, so the figure is the bad-byte sum.
        let ms = abort_lost_ms(true, &t, &[(0, bytes)], rate);
        assert!((ms - want).abs() < 1e-6, "{case}: {ms}");
    }
}

#[test]
fn classify_damage_tiers() {
    for (sectors, ms, tier) in [
        (0, 0.0, Clean),
        (1, 5.0, Cosmetic),
        (10, 0.0, Cosmetic),
        (50, 999.0, Cosmetic),
        (51, 0.0, Moderate),
        (10, 1_000.0, Moderate),
        (499, 0.0, Moderate),
        (500, 0.0, Serious),
        (10, 30_000.0, Serious),
        // Every NaN comparison is false: it must not fall through to Cosmetic.
        (10, f64::NAN, Serious),
    ] {
        assert_eq!(classify_damage(sectors, ms), tier, "{sectors} {ms}");
    }
}

// Both the bad-byte count and its divisor are the passed title's: one away from LBA 0, with
// damage outside it that must not count.
#[test]
fn end_of_recovery_lost_ms_scopes_divisor_to_the_passed_title() {
    let title = at_rate(test_title(1000, 100), 2_000_000, 50.0);
    let ms = end_of_recovery_lost_ms(&title, &[(0, 100_000), (1000 * 2048, 40_000)]);
    // 40_000 in-title bytes at 2_000_000 B / 50 s = 1 s.
    assert!((ms - 1_000.0).abs() < 1e-6, "expected 1s, got {ms}");
}

// ── The strategy's decisions ──

#[test]
fn plan_passes_single_vs_multipass() {
    let plan = |n| {
        let p = plan_passes(n);
        (p.multipass, p.sweep_passes, p.patch_passes, p.total_passes)
    };
    assert_eq!(plan(0), (false, 0, 0, 0));
    for n in 1u8..=10 {
        assert_eq!(plan(n), (true, 1, n, n + 2));
    }
    // 255 is reachable: the count is capped so that every pass is counted, never wrapped.
    assert_eq!(plan(u8::MAX), (true, 1, u8::MAX - 2, u8::MAX));
}

#[test]
fn scope_bad_bytes_follows_the_output_kind() {
    let title = test_title(0, 48_829);
    let (outside, inside) = ([(500_000_000u64, 2048u64)], [(1_000_000u64, 2048u64)]);
    for (case, iso, bad, want) in [
        ("a title, damage outside it", false, &outside[..], 0),
        ("a title, damage inside it", false, &inside, 2048),
        ("a disc image", true, &outside, 2048),
        ("a clean disc image", true, &[], 0),
    ] {
        let got = scope_bad_bytes(iso, bad, &title);
        assert_eq!(got, want, "{case}");
        assert_eq!(scope_converged(got), want == 0, "{case}");
    }
}

#[test]
fn patch_made_progress_zero_vs_nonzero() {
    assert!(!patch_made_progress(0));
    assert!(patch_made_progress(1));
    assert!(patch_made_progress(2048));
}

#[test]
fn patch_pass_decision_matrix() {
    use PatchDecision::{Continue, Converged, NoProgress};
    for (bad, recovered, want) in [
        (0, None, Converged),
        (0, Some(0), Converged),
        (0, Some(999), Converged),
        (2048, None, Continue),
        (2048, Some(0), NoProgress),
        (2048, Some(4096), Continue),
    ] {
        assert_eq!(patch_pass_decision(bad, recovered), want);
        let measured = patch_pass_decision_measured(Some(bad), recovered);
        assert_eq!(measured, want, "{bad} {recovered:?}");
    }
    // An unmeasured scope is not a converged one; a pass that recovered nothing is exhausted
    // whether or not the scope could be measured.
    for (recovered, want) in [
        (None, Continue),
        (Some(0), NoProgress),
        (Some(1_000_000), Continue),
    ] {
        let unmeasured = patch_pass_decision_measured(None, recovered);
        assert_eq!(unmeasured, want, "unmeasured {recovered:?}");
    }
}

// FAIL-OPEN GUARD: an empty mapfile (Pass 1 read nothing) has zero bad bytes, and zero good
// ones: it is not a complete rip.
#[test]
fn char_pre_pass_converged_requires_real_coverage() {
    for (bad, good, converged) in [
        (Some(0), 0, false),
        (Some(0), 4096, true),
        (Some(2048), 4096, false),
        (Some(2048), 0, false),
        (None, 4096, false),
        (None, 0, false),
    ] {
        assert_eq!(pre_pass_converged(bad, good), converged, "{bad:?} {good}");
    }
}

#[test]
fn the_scope_is_unmeasured_only_when_unscopable() {
    let (empty, t) = (DiscTitle::empty(), test_title(0, 2_000));
    let damage = &[(0u64, 4096u64)][..];
    for (iso, bad, title, want) in [
        (false, damage, &empty, None),
        (false, &[], &empty, Some(0)),
        (true, damage, &empty, Some(4096)),
        (false, damage, &t, Some(4096)),
    ] {
        assert_eq!(titles_scope_bad(iso, bad, &[title]), want);
    }
}

// An interrupted run scores the damage it found, never the part of the disc nobody read; an
// unfinished one is not Clean either.
#[test]
fn an_interrupted_run_is_scored_by_the_damage_it_found() {
    for (case, damaged, pending, tier) in [
        (
            "cancelled at once on a 66 GB disc",
            0,
            66_000_000_000,
            Cosmetic,
        ),
        ("300 MB found unreadable", 300 * 1024 * 1024, 0, Serious),
        ("less than a sector damaged", 512, 0, Cosmetic),
        ("nothing outstanding", 0, 0, Clean),
    ] {
        assert_eq!(interrupted_severity(damaged, pending), tier, "{case}");
    }
}

#[test]
fn an_interrupted_loss_is_zero_only_when_nothing_is_outstanding() {
    assert_eq!(interrupted_lost_ms(0, 0), 0.0);
    assert!(interrupted_lost_ms(2048, 0).is_nan());
    assert!(interrupted_lost_ms(0, 2048).is_nan());
}

#[test]
fn recovery_is_complete_requires_all_three() {
    for (aborted, unreadable, pending, complete) in [
        (false, 0, 0, true),
        (true, 0, 0, false),
        (false, 1, 0, false),
        (false, 0, 1, false),
        (true, 1, 1, false),
    ] {
        let got = recovery_is_complete(aborted, unreadable, pending);
        assert_eq!(got, complete, "{aborted} {unreadable} {pending}");
    }
}

#[test]
fn end_of_recovery_promotion_covers_every_maybe_state() {
    let (from, to) = end_of_recovery_promotion();
    assert_eq!(to, Unreadable);
    // A surviving maybe-state would be retried for ever instead of reported as lost.
    assert!(from.contains(&NonTrimmed) && from.contains(&NonScraped));
    assert!(!from.contains(&Finished) && !from.contains(&NonTried));
    // What is promoted must be what the rest of the module calls damage.
    let damage = crate::recovery::mapfile::damage_sector_statuses();
    assert!(from.iter().all(|st| damage.contains(st)), "{from:?}");
    let bad = bad_sector_statuses();
    assert!(bad.contains(&NonTrimmed) && bad.contains(&Unreadable));
    assert!(!bad.contains(&Finished));
}

#[test]
fn bad_sector_count_counts_every_sector_begun() {
    for (unreadable, pending, want) in [
        (0, 0, 0),
        (1, 0, 1),
        (2047, 0, 1),
        (2048, 0, 1),
        (0, 2048, 1),
        (4096, 2048, 3),
        // The sum saturates instead of wrapping to a tiny damage count.
        (u64::MAX, u64::MAX, u64::MAX.div_ceil(2048)),
    ] {
        let got = bad_sector_count(unreadable, pending);
        assert_eq!(got, want, "{unreadable} {pending}");
    }
}

// The final verdict scores damage, unreadable and retryable, never un-attempted disc: 64 GB
// unread must not count as some 33M bad sectors.
#[test]
fn the_final_score_counts_damage_and_ignores_un_attempted_sectors() {
    let unread = MapStats {
        bytes_total: 66_000_000_000,
        bytes_good: 2_000_000_000,
        bytes_pending: 64_000_000_000,
        bytes_nontried: 64_000_000_000,
        ..MapStats::default()
    };
    assert_eq!(end_of_recovery_bad_sectors(&unread), 0);
    let damaged = MapStats {
        bytes_unreadable: 8 * 2048,
        bytes_pending: 4 * 2048 + 1_000_000_000,
        bytes_nontried: 1_000_000_000,
        bytes_retryable: 4 * 2048,
        num_bad_ranges: 2,
        ..unread
    };
    assert_eq!(end_of_recovery_bad_sectors(&damaged), 12);
}

#[test]
fn the_title_set_folds_count_every_ripped_title() {
    let (a, b) = (test_title(0, 100), test_title(1000, 100));
    let bad = [(10 * 2048, 2048), (1010 * 2048, 4096), (5000 * 2048, 2048)];
    assert_eq!(titles_scope_bad(false, &bad, &[&a, &b]), Some(6144));
    assert_eq!(titles_abort_lost_bytes(false, &[&a, &b], &bad), 6144);
    // Whole-disc scope is one count, not one per title.
    assert_eq!(titles_scope_bad(true, &bad, &[&a, &b]), Some(8192));
    assert_eq!(titles_abort_lost_bytes(true, &[&a, &b], &bad), 8192);
    // One extent-less title makes the set unmeasured, whatever the others say.
    let empty = DiscTitle::empty();
    assert_eq!(titles_scope_bad(false, &bad, &[&a, &empty]), None);
    assert!(titles_lost_ms(&[&a, &empty], &bad).is_nan());
    let ms = titles_lost_ms(&[&a, &b], &bad);
    let one = |t, n| end_of_recovery_lost_ms(t, &bad[n..=n]);
    assert!((ms - (one(&a, 0) + one(&b, 1))).abs() < 1e-6, "{ms}");
}

#[test]
fn a_timed_loss_past_the_tolerance_aborts_beside_a_title_that_cannot_be_timed() {
    // 7200 s over 100 sectors: 72 s a sector.
    let (a, empty) = (test_title(0, 100), DiscTitle::empty());
    let bad = [(0u64, 10 * 2048u64)];
    for (titles, secs, aborts) in [
        (&[&a, &empty][..], 30, true),
        (&[&a, &empty], 3600, false),
        (&[&empty], 30, false),
    ] {
        let v = loss_verdict(false, titles, &bad, secs);
        assert!(v.lost_ms.is_nan(), "{v:?}");
        assert_eq!(v.aborts, aborts, "{v:?}");
    }
}

fn video_title(
    resolution: libfreemkv::Resolution,
    secondary: bool,
    format: libfreemkv::ContentFormat,
) -> DiscTitle {
    let video = libfreemkv::Stream::Video(libfreemkv::VideoStream {
        pid: 0x1011,
        codec: libfreemkv::Codec::H264,
        resolution,
        frame_rate: libfreemkv::FrameRate::F23_976,
        hdr: libfreemkv::HdrFormat::Sdr,
        color_space: libfreemkv::ColorSpace::Bt709,
        display_aspect: None,
        secondary,
        label: Default::default(),
        measured_cicp: None,
    });
    DiscTitle {
        content_format: format,
        streams: vec![video],
        ..DiscTitle::empty()
    }
}

#[test]
fn estimated_rates_follow_the_video_class_and_ignore_secondary_video() {
    use libfreemkv::{ContentFormat as F, Resolution as R};
    for (resolution, secondary, format, rate) in [
        (R::R2160p, false, F::BdTs, 7_500_000.0),
        (R::R1080p, false, F::MpegPs, 3_750_000.0),
        (R::R480p, false, F::BdTs, 750_000.0),
        (R::Unknown, false, F::BdTs, 3_750_000.0),
        (R::Unknown, false, F::DvdPs, 750_000.0),
        // A secondary video stream does not classify the title: falls to the container.
        (R::R2160p, true, F::BdTs, 3_750_000.0),
        (R::R480p, true, F::BdTs, 3_750_000.0),
    ] {
        let title = video_title(resolution, secondary, format);
        let case = format!("{resolution:?} {format:?} secondary={secondary}");
        assert_eq!(title_bytes_per_sec(&title), rate, "{case}");
    }
}

#[test]
fn title_rate_takes_size_from_extents_and_duration_from_clips() {
    let t = at_rate(test_title(0, 1000), 0, 2.0);
    assert_eq!(title_bytes_per_sec(&t), 1_024_000.0);
    let clip = |secs: f64| libfreemkv::Clip {
        marks_on_pes_clock: true,
        clip_id: "00001".into(),
        in_time: 0,
        out_time: 1,
        duration_secs: secs,
        source_packets: 0,
        feed_span: None,
    };
    let mut t = at_rate(DiscTitle::empty(), 1_000_000, 0.0);
    t.clips = vec![clip(30.0), clip(f64::NAN), clip(70.0)];
    assert_eq!(title_bytes_per_sec(&t), 10_000.0);
}

// ── The strategy loop ──

// max_passes == 0 is one `recovery::copy` dispatch: no sweep/patch split, no abort gate.
#[test]
fn multipass_rip_single_pass_mode_is_one_dispatch_no_retry_loop() {
    let mut rip = Rip::of(test_disc(256, vec![]));
    rip.job.raw = false;
    let r = rip.rip(image(0), clean(256));
    assert_eq!(r.passes, 1, "{r:?}");
    assert_eq!((r.unreadable_bytes, r.pending_bytes), (0, 0));
    assert_eq!(r.good_bytes, 256 * 2048);
    assert!(r.complete && !r.halted && !r.aborted_for_loss, "{r:?}");
    assert_eq!(r.main_lost_ms, 0.0);
}

#[test]
fn multipass_rip_clean_disc_converges_with_zero_patch_passes() {
    let r = Rip::of(test_disc(4096, vec![])).rip(image(5), clean(4096));
    assert_eq!(r.passes, 1, "sweep only — no patch pass needed");
    assert_eq!((r.unreadable_bytes, r.pending_bytes), (0, 0));
    assert_eq!(r.good_bytes, 4096 * 2048);
    assert!(r.complete && !r.halted && !r.aborted_for_loss, "{r:?}");
    assert_eq!(r.main_lost_ms, 0.0);
}

// Counters can't tell right-bytes-at-right-LBA from zeros-at-wrong-LBA.
#[test]
fn multipass_rip_writes_each_sector_to_its_own_lba() {
    let rip = Rip::of(test_disc(256, vec![]));
    let r = rip.rip(image(5), marked(256, 0xA1, |_, _| None));
    assert_eq!(r.good_bytes, 256 * 2048);
    assert!(r.complete);
    let written = std::fs::read(&rip.iso).unwrap();
    for (lba, sector) in written.chunks(2048).enumerate() {
        assert_eq!(sector[..4], (lba as u32).to_le_bytes(), "LBA {lba}");
    }
}

// One sector fails Pass 1's touch, then reads: one patch pass recovers it and the loop ends,
// well under the cap. A title rip with no extents to scope by must not take its 0 scoped bad
// bytes for "converged" and skip that pass.
#[test]
fn multipass_rip_recoverable_bad_sector_converges_after_a_patch_pass() {
    for (case, opts) in [("disc image", image(5)), ("unscopable titles", titles(5))] {
        let rip = Rip::of(test_disc(4096, vec![]));
        let r = rip.rip(opts, marked(4096, 0, heals_after(1000, 1)));
        assert_eq!(r.passes, 2, "{case}: sweep + exactly 1 patch pass");
        let left = (r.unreadable_bytes, r.pending_bytes);
        assert_eq!(left, (0, 0), "{case}: fully recovered");
        assert!(r.complete && !r.halted, "{case}: {r:?}");
        assert!(!r.aborted_for_loss, "{case}: {r:?}");
    }
}

#[test]
fn multipass_rip_permanent_loss_past_tolerance_aborts() {
    let r = Rip::of(test_disc(4096, vec![])).rip(image(5), never_heals());
    // Exact: the first patch pass heals the bad sector's readable neighbours, so the loop must
    // stop on the pass that recovered nothing, not on the one that made progress.
    assert_eq!(r.passes, 3, "1 sweep + 2 patch passes");
    assert!(r.unreadable_bytes > 0, "the sector was never recovered");
    assert!(r.aborted_for_loss, "zero tolerance + confirmed loss");
    assert!(!r.halted && !r.complete, "{r:?}");
}

// One sector heals (so NoProgress never fires), one never does (so Converged never fires).
fn one_heals_one_does_not() -> impl SectorSource {
    let (mut heals, mut never) = (heals_after(1000, 1), heals_after(6000, u32::MAX));
    marked(8192, 0, move |lba, count| {
        heals(lba, count).or_else(|| never(lba, count))
    })
}

#[test]
fn multipass_rip_respects_max_passes_bound_even_with_ongoing_progress() {
    let r = Rip::of(test_disc(8192, vec![])).rip(image(1), one_heals_one_does_not());
    assert_eq!(r.passes, 2, "sweep + exactly the 1 allowed patch pass");
    assert!(!r.complete, "the permanent spot is still bad");
    assert!(r.unreadable_bytes > 0);
}

// A permanently bad sector OUTSIDE the title: a title rip converges without a patch pass; a disc
// image counts the whole disc, patches until a pass recovers nothing, then aborts.
#[test]
fn multipass_rip_scope_bad_bytes_wiring_drives_convergence_by_output_kind() {
    let rip = |opts| {
        let reader = marked(8192, 0, heals_after(6000, u32::MAX));
        Rip::of(test_disc(8192, vec![test_title(0, 2000)])).rip(opts, reader)
    };
    let mkv = rip(titles(5));
    assert_eq!(mkv.passes, 1, "no patch pass ran: {mkv:?}");
    assert_eq!(mkv.unreadable_bytes, 0, "no patch pass tried it: {mkv:?}");
    assert!(mkv.pending_bytes > 0 && !mkv.complete, "{mkv:?}");
    assert_eq!(mkv.lost_bytes, 0);
    assert!(!mkv.aborted_for_loss, "loss is entirely out of scope");

    let iso = rip(image(5));
    assert_eq!(iso.passes, 3, "1 sweep + 2 patch passes: {iso:?}");
    assert!(iso.aborted_for_loss, "ISO scope counts every byte");
    assert_eq!(iso.lost_bytes, iso.unreadable_bytes);
}

// Decryption is orthogonal to the read policy (EO6): a decrypting multipass rip reads and
// writes its image like a raw one, and its map says so.
#[test]
fn a_decrypting_multipass_job_runs() {
    let mut rip = Rip::of(test_disc(256, vec![]));
    rip.job.raw = false;
    let (reader, reads) = recorded(0xA1, |_, _| None);
    rip.rip(image(5), reader);
    assert!(!reads.lock().unwrap().is_empty(), "the rip read the disc");
    assert!(rip.iso.exists(), "the rip wrote its image");
    assert_eq!(Mapfile::load(&rip.map()).unwrap().is_raw(), Some(false));
}

#[test]
fn the_recovery_reports_each_milestone_in_order() {
    let damaged = Log::default();
    let rip = || Rip::of(test_disc(4096, vec![]));
    rip().rip_to(&damaged, image(5), never_heals());
    let want = "start 1,done 1,patches 5,start 2,done 2,start 3,done 3,no progress 3,promoted true";
    assert_eq!(damaged.milestones().join(","), want);

    let undamaged = Log::default();
    rip().rip_to(&undamaged, image(5), clean(4096));
    let want = "start 1,done 1,patches 5,converged 2,promoted true";
    assert_eq!(undamaged.milestones().join(","), want);

    let stopped = Log::default();
    stop_mid_sweep(&rip(), image(3), &stopped);
    let want = "start 1,done 1 halted,patches 3,stopped 2";
    assert_eq!(stopped.milestones().join(","), want);
}

// ── The loss gate on a real run ──

// The control of the two sabotage tests below: the same run, its mapfile untouched.
#[test]
fn multipass_rip_accepts_a_measurable_loss_under_a_generous_tolerance() {
    let r = Rip::of(whole_disc()).rip(tolerant(titles(5)), never_heals());
    assert!(!r.halted);
    assert!(r.unreadable_bytes > 0, "fixture check: {r:?}");
    assert!(r.main_lost_ms.is_finite() && r.main_lost_ms > 0.0, "{r:?}");
    assert!(!r.aborted_for_loss, "well inside the tolerance: {r:?}");
}

fn tolerant(opts: MultipassOpts) -> MultipassOpts {
    MultipassOpts {
        abort_on_lost_secs: GENEROUS,
        ..opts
    }
}

// The whole-disc byte count once got scaled by the main title's size and duration.
#[test]
fn iso_damage_outside_the_main_title_is_not_reported_as_main_title_loss() {
    let disc = test_disc(4096, vec![test_title(0, 100)]);
    let r = Rip::of(disc).rip(tolerant(image(5)), never_heals());
    assert!(r.unreadable_bytes > 0, "fixture check: {r:?}");
    assert_eq!(r.main_lost_ms, 0.0, "the main title was read perfectly");
    assert_eq!(r.severity, Cosmetic, "a handful of off-title sectors");
    assert!(r.aborted_for_loss, "an ISO tolerates no damaged byte");
    assert!(!r.complete, "a rip the gate refused is never complete");
}

// The mapfile becomes unreadable right as the patch loop ends.
#[test]
fn multipass_rip_aborts_when_the_mapfile_cannot_be_read_at_the_gate() {
    let rip = Rip::of(whole_disc());
    let sink = Log::on("exhausted", to_directory(rip.map()));
    let r = rip.rip_to(&sink, tolerant(titles(5)), never_heals());
    assert!(sink.did_fire(), "the sabotage never ran");
    sink.assert_logged(
        Level::Error,
        "mapfile could not be loaded to verify loss — forcing abort",
    );
    let cause = Mapfile::load(&rip.map()).expect_err("still unreadable");
    sink.assert_logged(Level::Error, &cause.to_string());
    assert!(r.main_lost_ms.is_nan(), "{r:?}");
    assert!(r.aborted_for_loss, "even under a tolerance: {r:?}");
    // The whole disc was swept: what is pending is retryable.
    assert!(r.lost_bytes > 0, "{r:?}");
    assert_eq!(r.lost_bytes, r.pending_bytes, "{r:?}");
    assert!(!r.complete && !r.halted, "{r:?}");
    assert_eq!(r.severity, Serious, "{r:?}");
    assert_eq!(sink.milestones().last().unwrap(), "unmeasured");
}

// Here the mapfile loads, but the promotion cannot be saved: its temporary is a directory.
#[test]
fn multipass_rip_aborts_when_the_end_of_recovery_promotion_cannot_be_persisted() {
    let rip = Rip::of(whole_disc());
    let tmp = crate::recovery::mapfile::with_suffix(&rip.map(), ".tmp");
    let sink = Log::on("exhausted", to_directory(tmp.clone()));
    let r = rip.rip_to(&sink, tolerant(titles(5)), never_heals());
    assert!(sink.did_fire(), "the sabotage never ran");
    assert!(tmp.is_dir(), "the mapfile must still be unwritable");
    let unreadable = sink.logged(Level::Error, "mapfile could not be loaded");
    assert_eq!(unreadable, 0, "the other fail-safe ran");
    let reported = sink.logged(Level::Warn, "failed to flush promoted mapfile")
        + sink.logged(Level::Warn, "end-of-recovery promotion failed");
    assert!(reported > 0, "a failed promotion must be reported");
    sink.assert_logged(Level::Error, "damage record is incomplete");
    assert!(r.main_lost_ms.is_nan(), "{r:?}");
    assert!(r.aborted_for_loss && !r.complete, "{r:?}");
    assert_eq!(r.severity, Serious);
    assert_eq!(sink.milestones().last().unwrap(), "promoted false");
}

#[test]
fn an_aborted_rip_with_no_counted_damage_is_not_badged_clean() {
    let rip = Rip::of(whole_disc());
    let sink = Log::on("skipping remaining patch passes", to_directory(rip.map()));
    let r = rip.rip_to(&sink, image(3), clean(4096));
    assert!(sink.did_fire());
    assert!(r.aborted_for_loss);
    assert_eq!(r.unreadable_bytes + r.pending_bytes, 0, "{r:?}");
    assert_eq!(r.severity, Serious);
}

#[test]
fn an_accepted_loss_that_cannot_be_timed_is_scored_by_its_sectors() {
    let r = Rip::of(test_disc(4096, vec![])).rip(tolerant(titles(5)), never_heals());
    assert!(r.unreadable_bytes > 0);
    assert!(r.main_lost_ms.is_nan() && !r.aborted_for_loss, "{r:?}");
    assert_eq!(r.lost_bytes, r.unreadable_bytes);
    assert_eq!(r.severity, Cosmetic);
}

#[test]
fn an_abort_on_the_timed_loss_says_so_beside_a_title_that_cannot_be_timed() {
    let mut rip = Rip::of(test_disc(
        4096,
        vec![test_title(0, 2000), DiscTitle::empty()],
    ));
    rip.job.selection = crate::Selection::Titles(vec![0, 1]);
    let opts = MultipassOpts {
        abort_on_lost_secs: 1,
        ..titles(5)
    };
    let sink = Log::default();
    let r = rip.rip_to(&sink, opts, never_heals());
    assert!(r.aborted_for_loss && r.main_lost_ms.is_nan(), "{r:?}");
    sink.assert_logged(Level::Warn, "already exceeds 1 seconds");
}

// ── Which titles are measured ──

// Loss is measured over the titles being ripped (`Job::selection`), not `disc.titles[0]`.
#[test]
fn loss_is_measured_over_the_selected_titles_not_the_first_one() {
    let rip = |bad: u32| {
        // Title 0 is a short intro; the chosen title 1 spans [2000, 4096).
        let mut rip = Rip::of(test_disc(
            4096,
            vec![test_title(0, 100), test_title(2000, 2096)],
        ));
        rip.job.selection = crate::Selection::Titles(vec![1]);
        rip.rip(titles(5), marked(4096, 0, heals_after(bad, u32::MAX)))
    };
    let chosen = rip(3000);
    assert!(chosen.passes > 1, "earns patch passes: {chosen:?}");
    assert!(chosen.aborted_for_loss, "{chosen:?}");
    assert!(chosen.main_lost_ms > 0.0, "{chosen:?}");
    let intro = rip(50);
    assert_eq!(intro.passes, 1, "earns no patch pass: {intro:?}");
    assert!(!intro.aborted_for_loss, "{intro:?}");
    assert_eq!(intro.main_lost_ms, 0.0, "{intro:?}");
}

fn first_lbas(titles: &[&DiscTitle]) -> Vec<u32> {
    titles.iter().map(|t| t.extents[0].start_lba).collect()
}

#[test]
fn measured_titles_follow_the_selection_and_never_come_back_empty() {
    use crate::Selection;
    let disc = test_disc(4096, vec![test_title(0, 10), test_title(100, 10)]);
    let job = |sel| raw_job(Path::new("x.iso")).with_selection(sel);
    let one = measured_titles(&disc, &job(Selection::Titles(vec![1])));
    assert_eq!(first_lbas(&one), [100]);
    let main = measured_titles(&disc, &job(Selection::MainMovie));
    assert_eq!(first_lbas(&main)[0], 0, "MainMovie is title 0");
    let none = measured_titles(&disc, &job(Selection::Titles(vec![9])));
    assert_eq!(none.len(), 1);
    assert!(none[0].extents.is_empty(), "unmeasurable, never clean");
}

// A whole-disc image's selection that needs review (Episodes without a roster) still
// measures its damage, over the review candidates: measuring never authorizes or refuses.
#[test]
fn measured_titles_of_a_selection_needing_review_are_its_candidates() {
    let clip = |id, name, lba, language| DiscTitle {
        extents: test_title(lba, 10).extents,
        ..crate::test_fixtures::clip_title(id, name, 100.0, language)
    };
    let disc =
        crate::test_fixtures::disc_of(vec![clip(1, "a", 0, "eng"), clip(2, "b", 100, "deu")]);
    let job = raw_job(Path::new("x.iso")).with_selection(crate::Selection::Episodes);
    assert_eq!(first_lbas(&measured_titles(&disc, &job)), [0, 100]);
}

fn audio_title(extents: &[(u32, u32)], language: &str) -> DiscTitle {
    let extents: Vec<_> = extents
        .iter()
        .map(|&(start_lba, sector_count)| libfreemkv::disc::Extent {
            start_lba,
            sector_count,
        })
        .collect();
    let mut title = test_title(0, extents.iter().map(|e| e.sector_count).sum());
    title.selection_evidence.segments =
        libfreemkv::disc::ContentSegment::from_cell_extents(&extents);
    title.extents = extents;
    title
        .streams
        .push(libfreemkv::Stream::Audio(libfreemkv::AudioStream {
            pid: 0x80,
            codec: libfreemkv::Codec::Ac3,
            channels: libfreemkv::AudioChannels::Stereo,
            language: language.into(),
            sample_rate: libfreemkv::SampleRate::S48,
            secondary: false,
            purpose: libfreemkv::LabelPurpose::Normal,
            label: Default::default(),
        }));
    title
}

fn german() -> crate::StreamFilter {
    crate::StreamFilter::Langs(vec!["deu".into()])
}

// Title 0 (English) and a branch variant (German) share one cell; each has its own other
// cell. LBA 1000 is inside the variant only.
fn variant_disc() -> Disc {
    let eng = audio_title(&[(0, 100), (300, 60)], "eng");
    let deu = audio_title(&[(0, 100), (1000, 50)], "deu");
    test_disc(4096, vec![eng, deu])
}
const MAIN_SIZE: Option<u64> = Some(160 * 2048);
const VARIANT_SIZE: Option<u64> = Some(150 * 2048);

#[test]
fn measured_scope_and_progress_follow_the_audio_filter_to_the_variant() {
    let run = |audio| {
        let (mut rip, log) = (Rip::of(variant_disc()), Log::default());
        rip.job.streams.audio = audio;
        let r = rip.rip_to(&log, titles(3), never_heals());
        let bad = log.ticks.lock().unwrap().iter().any(|t| t.1 > 0);
        (r, log, bad)
    };
    let (all, log, bad) = run(crate::StreamFilter::All);
    assert_eq!(all.passes, 1, "damage outside title 0: {all:?}");
    assert_eq!(all.main_lost_ms, 0.0);
    assert!(!bad, "no progress tick reports damage in title 0");
    log.assert_main_title(MAIN_SIZE);

    let (de, log, bad) = run(german());
    assert!(de.passes > 1, "the variant is measured: {de:?}");
    assert!(de.main_lost_ms > 0.0, "{de:?}");
    assert!(bad, "live progress reports damage in the same main title");
    log.assert_main_title(VARIANT_SIZE);
}

#[test]
fn measured_titles_follow_the_job_audio_filter() {
    let disc = variant_disc();
    let mut job = raw_job(Path::new("x.iso"));
    for (audio, second_cell, title) in [(crate::StreamFilter::All, 300, 0), (german(), 1000, 1)] {
        job.streams.audio = audio;
        let measured = measured_titles(&disc, &job);
        assert_eq!(measured[0].extents[1].start_lba, second_cell);
        assert_eq!(progress_main_title(&disc, &job), Some(title));
    }
}

// A selection that resolves to nothing has no main title: progress reports none, not title 0.
#[test]
fn an_empty_selection_has_no_main_title_in_progress() {
    for selection in [vec![], vec![9]] {
        let (mut rip, log) = (Rip::of(variant_disc()), Log::default());
        rip.job.selection = crate::Selection::Titles(selection);
        rip.rip_to(&log, titles(2), clean(4096));
        log.assert_main_title(None);
    }
}

// Every single-pass route reports the cut the audio filter picks as its main title: the
// scoped and unscoped single pass of `recover`, the per-invocation `one_pass` and a run over a
// held disc.
#[test]
fn single_passes_report_the_audio_picked_main_title() {
    let german_rip = || {
        let mut rip = Rip::of(variant_disc());
        rip.job.streams.audio = german();
        (rip, Log::default())
    };
    for scope in [Some(&[(0u32, 4096u32)][..]), None] {
        let (rip, log) = german_rip();
        rip.recover(titles(0), &mut Host::of(clean(4096)), scope, &log)
            .unwrap();
        log.assert_main_title(VARIANT_SIZE);
    }
    let (rip, log) = german_rip();
    let halt = crate::EngineHalt::new(&rip.op, None);
    let mut reader = clean(4096);
    one_pass(
        &rip.disc,
        &mut reader,
        &rip.iso,
        &rip.job,
        true,
        &log,
        &halt,
    )
    .unwrap();
    log.assert_main_title(VARIANT_SIZE);
    let (rip, log) = german_rip();
    let job = (&rip.job, false);
    crate::test_fixtures::run_image(&rip.disc, &mut clean(4096), &rip.iso, job, &log).unwrap();
    log.assert_main_title(VARIANT_SIZE);
}

// An Episodes recovery on a disc without a roster needs review: progress reports its first
// candidate, the audio-preferred one of two aliased cuts (title 1), not title 0 or none.
#[test]
fn progress_of_a_selection_needing_review_is_its_first_candidate() {
    let cut = &[(0, 100), (300, 60)];
    let titles = vec![audio_title(cut, "eng"), audio_title(cut, "deu")];
    let disc = test_disc(4096, titles);
    let mut job = raw_job(Path::new("x.iso")).with_selection(crate::Selection::Episodes);
    job.streams.audio = german();
    assert!(crate::resolve_selection(&disc, &job.selection, &job.streams.audio, None).is_err());
    assert_eq!(progress_main_title(&disc, &job), Some(1));
}

// ── Re-running on the same image ──

/// Run 1 of a rerun test, sectors marked 0xA1: stopped once it reaches sector 2000. Returns the
/// sectors it finished.
fn stop_mid_sweep(rip: &Rip, opts: MultipassOpts, sink: &dyn Sink) -> Vec<u32> {
    let op = Halt::new();
    let stop = op.clone();
    let mut reader = marked(4096, 0xA1, move |lba, count| {
        if lba + u32::from(count) > 2000 {
            stop.cancel();
        }
        None
    });
    let (disc, iso, job) = (&rip.disc, &rip.iso, &rip.job);
    let out = multipass_rip_with(&op, disc, &mut reader, iso, job, &opts, sink);
    assert!(out.is_stopped(), "{out:?}");
    let r = out.value().expect("a partial result");
    assert!(r.halted, "fixture check: {r:?}");
    assert_eq!(r.severity, Cosmetic, "unread is not damage");
    finished_lbas(&rip.map())
}

fn finished_lbas(map: &Path) -> Vec<u32> {
    let map = Mapfile::load(map).expect("run 1 left a mapfile");
    let finished: Vec<u32> = map
        .ranges_with(&[Finished])
        .iter()
        .flat_map(|&(pos, size)| (pos / 2048) as u32..((pos + size) / 2048) as u32)
        .collect();
    assert!(finished.len() > 100, "fixture check: run 1 read nothing");
    finished
}

/// Run 2, sectors marked 0xB2, touched nothing run 1 had `finished` and recovered the rest.
fn assert_resumes(rip: &Rip, finished: &[u32], opts: MultipassOpts) {
    let (reader, reads) = recorded(0xB2, |_, _| None);
    let r = rip.rip(opts, reader);
    let reads = reads.lock().unwrap();
    let reread = finished.iter().find(|l| reads.contains(l));
    assert_eq!(reread, None, "run 2 re-read a finished sector");
    for &lba in [0, finished.len() / 2, finished.len() - 1].map(|i| &finished[i]) {
        assert_eq!(marker_at(&rip.iso, lba), 0xA1, "LBA {lba} was overwritten");
    }
    assert!(r.complete, "run 2 must finish the recovery: {r:?}");
    assert_eq!(r.good_bytes, 4096 * 2048, "{r:?}");
}

#[test]
fn a_rerun_after_an_abort_for_loss_resumes_instead_of_wiping_the_image() {
    let rip = Rip::of(whole_disc());
    let first = rip.rip(image(3), marked(4096, 0xA1, heals_after(1000, u32::MAX)));
    assert!(first.aborted_for_loss, "fixture check: {first:?}");
    assert_resumes(&rip, &finished_lbas(&rip.map()), image(3));
}

#[test]
fn a_rerun_after_a_stop_mid_sweep_resumes_instead_of_wiping_the_image() {
    let rip = Rip::of(whole_disc());
    let finished = stop_mid_sweep(&rip, image(3), &NoopSink);
    assert_resumes(&rip, &finished, image(3));
}

/// Run 2 read every sector run 1 had `finished` again and wrote it: raw and decrypted sectors
/// are never spliced into one image.
fn assert_swept_fresh(rip: &Rip, finished: &[u32], reads: &Reads) {
    let reads = reads.lock().unwrap();
    let kept = finished.iter().find(|l| !reads.contains(l));
    assert_eq!(kept, None, "run 2 kept run 1's other-mode sectors");
    assert_eq!(marker_at(&rip.iso, finished[0]), 0xB2);
}

fn assert_a_mode_switch_sweeps_fresh(run1_raw: bool, between: impl FnOnce(&Rip)) {
    let opts = |raw| if raw { image(3) } else { image(0) };
    let mut rip = Rip::of(whole_disc());
    rip.job.raw = run1_raw;
    let finished = stop_mid_sweep(&rip, opts(run1_raw), &NoopSink);
    between(&rip);
    rip.job.raw = !run1_raw;
    let (reader, reads) = recorded(0xB2, |_, _| None);
    let second = rip.rip(opts(!run1_raw), reader);
    assert_swept_fresh(&rip, &finished, &reads);
    assert!(second.complete, "{second:?}");
}

#[test]
fn a_multipass_rerun_never_resumes_a_decrypted_partial() {
    assert_a_mode_switch_sweeps_fresh(false, |_| {});
}

#[test]
fn a_decrypting_rerun_never_resumes_a_raw_multipass_partial() {
    assert_a_mode_switch_sweeps_fresh(true, |_| {});
}

// Pass 1's "only a map proven raw" rule alone: the partial's map predates the mode stamp.
#[test]
fn an_unstamped_decrypted_partial_is_not_resumed_by_multipass() {
    assert_a_mode_switch_sweeps_fresh(false, |rip| {
        let text = std::fs::read_to_string(rip.map()).unwrap();
        assert!(text.contains("# freemkv-raw: 0\n"), "fixture check: {text}");
        std::fs::write(rip.map(), text.replace("# freemkv-raw: 0\n", "")).unwrap();
    });
}

// The sweep's own guard alone: a direct resuming sweep in decrypt mode over a raw partial.
#[test]
fn a_resuming_decrypted_sweep_never_continues_a_raw_partial() {
    let rip = Rip::of(whole_disc());
    let finished = stop_mid_sweep(&rip, image(3), &NoopSink);
    let (mut reader, reads) = recorded(0xB2, |_, _| None);
    let opts = SweepOptions {
        decrypt: true,
        resume: true,
        skip_on_error: true,
        ..Default::default()
    };
    crate::test_api::sweep(&rip.disc, &mut reader, &rip.iso, &opts).expect("run 2");
    assert_swept_fresh(&rip, &finished, &reads);
}

// The mode stamp round-trips, and a malformed one is refused rather than read as unknown.
#[test]
fn the_raw_mode_stamp_round_trips_and_a_bad_one_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("out.iso.mapfile");
    let mut map = Mapfile::create(&path, 4096, "t").unwrap();
    assert_eq!(map.is_raw(), None);
    map.set_raw(true);
    map.flush().unwrap();
    assert_eq!(Mapfile::load(&path).unwrap().is_raw(), Some(true));
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, text.replace("freemkv-raw: 1", "freemkv-raw: yes")).unwrap();
    assert!(Mapfile::load(&path).is_err());
}

// Decrypted naming may also probe LBA 256, so this checks coverage, not a count that a probe
// could make up for a missing sector.
fn assert_whole_disc_read(reads: &Reads) {
    let observed: std::collections::BTreeSet<u32> = reads.lock().unwrap().iter().copied().collect();
    assert!(observed.into_iter().eq(0..4096), "a sector was not read");
}

// copy's dispatch guard alone: a FINISHED raw image re-requested as a decrypted copy is read
// again, not reported done, and the user is told the image is overwritten.
#[test]
fn a_finished_raw_image_rerun_as_a_decrypted_copy_is_read_again() {
    let mut rip = Rip::of(whole_disc());
    let first = rip.rip(image(3), marked(4096, 0xA1, |_, _| None));
    assert!(first.complete, "fixture check: {first:?}");
    rip.job.raw = false;
    let (reader, reads) = recorded(0xB2, |_, _| None);
    let sink = Log::default();
    let second = rip.rip_to(&sink, image(0), reader);
    assert!(second.complete, "{second:?}");
    assert_whole_disc_read(&reads);
    assert_eq!(marker_at(&rip.iso, 4095), 0xB2);
    sink.assert_logged(Level::Warn, "other raw/decrypt mode");
}

// The user is told an other-mode image is overwritten when it is, once, and only then.
#[test]
fn an_other_mode_image_is_said_to_be_overwritten_only_when_it_is() {
    for (case, in_drive, resume_sweep, image_there, stopped, written, said) in [
        ("another disc", 'b', None, true, false, false, 0),
        (
            "another disc, resumed",
            'b',
            Some(true),
            true,
            false,
            false,
            0,
        ),
        (
            "another disc, afresh",
            'b',
            Some(false),
            true,
            false,
            true,
            1,
        ),
        ("the same disc", 'a', None, true, false, true, 1),
        (
            "the same disc, resumed",
            'a',
            Some(true),
            true,
            false,
            true,
            1,
        ),
        ("no image", 'a', None, false, false, true, 0),
        ("stopped", 'a', None, true, true, false, 0),
    ] {
        for max_passes in [0, 3] {
            let mut rip = Rip::of(disc_with_hash('a'));
            finished_image(&rip, Some(false));
            edit_map(&rip.map(), |map| {
                crate::recovery::mapfile::stamp_identity(map, &rip.disc, None);
            });
            if !image_there {
                std::fs::remove_file(&rip.iso).unwrap();
            }
            rip.disc = disc_with_hash(in_drive);
            let opts = MultipassOpts {
                resume_sweep,
                ..image(max_passes)
            };
            let op = Halt::new();
            if stopped {
                op.cancel();
            }
            let mut reader = marked(4096, 0xB2, |_, _| None);
            let (disc, iso, job, sink) = (&rip.disc, &rip.iso, &rip.job, Log::default());
            let out = multipass_rip_with(&op, disc, &mut reader, iso, job, &opts, &sink);
            let case = format!("{case}, max_passes {max_passes}: {out:?}");
            let marker = if written { 0xB2 } else { 0xA1 };
            assert_eq!(marker_at(iso, 3000), marker, "{case}");
            let lines = sink.logged(Level::Warn, "other raw/decrypt mode");
            assert_eq!(lines, said, "{case}");
        }
    }
}

/// An earlier rip: every sector Finished and marked 0xA1, its map naming `raw`.
fn finished_image(rip: &Rip, raw: Option<bool>) {
    plant(
        &rip.disc,
        &rip.iso,
        (0xA1, 4096),
        raw,
        &[(0..4096, Finished)],
    );
}

// "No image" is missing or an empty regular file. A device reports length 0 whatever it
// holds, so another disc's map beside one is still refused, never dropped.
#[test]
fn only_a_missing_or_empty_regular_file_counts_as_no_image() {
    use crate::recovery::no_image;
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("out.iso");
    assert!(no_image(&iso).unwrap());
    std::fs::write(&iso, b"").unwrap();
    assert!(no_image(&iso).unwrap());
    std::fs::write(&iso, b"x").unwrap();
    assert!(!no_image(&iso).unwrap());
    assert!(!no_image(dir.path()).unwrap());
    #[cfg(unix)]
    assert!(!no_image(Path::new("/dev/null")).unwrap());
}

// A consumer that deletes the ISO after muxing leaves `<iso>.mapfile` behind. Another
// disc's map over NO image guards nothing: the next rip sweeps fresh. With the image
// still there, the refusal stands.
#[test]
fn another_discs_mapfile_is_refused_only_while_its_image_exists() {
    let mut rip = Rip::of(disc_with_hash('a'));
    let run = |rip: &Rip, opts| rip.try_rip(&opts, clean(4096), &NoopSink);
    assert!(run(&rip, image(3)).expect("disc A").complete);
    rip.disc = disc_with_hash('b');
    for opts in [image(3), image(0)] {
        let refused = run(&rip, opts).expect_err("disc A's image is still there");
        let mismatch = Error::MapfileInvalid {
            kind: "disc-mismatch",
        };
        assert_eq!(format!("{refused:?}"), format!("{mismatch:?}"));
    }
    for opts in [image(0), image(3)] {
        std::fs::remove_file(&rip.iso).unwrap();
        let fresh = run(&rip, opts).expect("a stale map with no image must not block disc B");
        assert!(fresh.complete, "{fresh:?}");
    }
    let map = Mapfile::load(&rip.map()).unwrap();
    assert_eq!(map.disc_hash(), Some("b".repeat(40).as_str()));
}

// `resume_sweep` overrides the host's default (resume iff a mapfile of this mode exists).
#[test]
fn resume_sweep_overrides_whether_the_sweep_rereads_a_finished_image() {
    for (case, resume_sweep, prior_run, rereads) in [
        ("by default", None, true, false),
        ("told to resume", Some(true), true, false),
        ("told not to resume", Some(false), true, true),
        ("told to resume, no map", Some(true), false, true),
    ] {
        let opts = || MultipassOpts {
            resume_sweep,
            ..image(2)
        };
        let rip = Rip::of(whole_disc());
        if prior_run {
            rip.rip(opts(), marked(4096, 0xA1, |_, _| None));
        }
        let (reader, reads) = recorded(0xB2, |_, _| None);
        rip.rip(opts(), reader);
        let n = reads.lock().unwrap().len();
        assert_eq!(n >= 4096, rereads, "{case}: {n}");
        assert!(rereads || n == 0, "{case}: {n}");
    }
}

// The first pass-1 start the recovery reports, over a half-finished map of a 256-sector disc.
#[test]
fn the_sweep_start_reports_only_the_progress_it_resumes_from() {
    for (case, resume_sweep, raw, image_sectors, sectors) in [
        ("resuming", None, Some(true), 256, 128),
        ("told not to resume", Some(false), Some(true), 256, 0),
        ("an unstamped map, told to", Some(true), None, 256, 128),
        ("an unstamped map, by default", None, None, 256, 0),
        ("no image", None, Some(true), 0, 0),
        ("a cut image", None, Some(true), 64, 64),
        // Cut before its volume descriptors end (48 sectors), it is read from the start.
        ("cut at 40", None, Some(true), 40, 0),
        ("cut at 47", None, Some(true), 47, 0),
        ("cut at 48", None, Some(true), 48, 48),
    ] {
        let (rip, log) = (Rip::of(test_disc(256, vec![])), Log::default());
        let half = [(0..128, Finished)];
        plant(&rip.disc, &rip.iso, (0, image_sectors), raw, &half);
        let opts = MultipassOpts {
            resume_sweep,
            ..image(1)
        };
        rip.rip_to(&log, opts, clean(256));
        assert_eq!(log.milestones()[0], "start 1", "{case}");
        assert_eq!(log.starts.lock().unwrap()[0].0, sectors * 2048, "{case}");
    }
}

// The pending bytes the sweep of a staged image starts from are what it will read: its scope's,
// the whole disc's when none is asked for, and an asked scope beside the staged one.
#[test]
fn the_first_pass_over_a_staged_image_starts_from_what_it_will_read() {
    let staged = Some(vec![(0, 8 * 2048)]);
    for (case, scope, staged, finished, want) in [
        (
            "sectors 4..8 and 32..40",
            Some(&[(0, 8), (32, 8)][..]),
            None,
            4,
            12,
        ),
        ("the whole disc", None, staged.clone(), 8, 4096 - 8),
        ("an added scope", Some(&[(32, 8)]), staged, 8, 8),
    ] {
        let disc = test_disc(4096, vec![test_title(0, 8)]);
        let (rip, log) = (
            Rip::of(disc).planted(&[(0..finished, Finished)]),
            Log::default(),
        );
        if let Some(staged) = staged {
            edit_map(&rip.map(), |map| map.set_scope(staged));
        }
        let opts = MultipassOpts {
            resume_sweep: Some(true),
            ..titles(1)
        };
        let mut host = Host::of(marked(4096, 0xB2, |_, _| None));
        rip.recover(opts, &mut host, scope, &log).expect(case);
        assert_eq!(log.starts.lock().unwrap()[0].1, want * 2048, "{case}");
    }
}

// A resumed multipass rip over an image shorter than its map reads only what the image lost.
#[test]
fn a_resumed_multipass_rip_does_not_re_read_what_a_cut_image_holds() {
    let rip = Rip::of(test_disc(4096, vec![]));
    let all = [(0..4096, Finished)];
    plant(&rip.disc, &rip.iso, (0x5A, 2048), None, &all);
    let (reader, reads) = recorded(0xB7, |_, _| None);
    let opts = MultipassOpts {
        resume_sweep: Some(true),
        ..image(2)
    };
    let r = rip.rip(opts, reader);
    assert!(r.complete, "{r:?}");
    assert!(reads.lock().unwrap().iter().all(|&l| l >= 2048));
    let img = std::fs::read(&rip.iso).unwrap();
    assert_eq!(img.len(), 4096 * 2048);
    let (kept, read) = img.split_at(2048 * 2048);
    assert!(kept.iter().all(|&b| b == 0x5A));
    assert!(read.chunks(2048).all(|s| s[4..].iter().all(|&b| b == 0xB7)));
}

#[test]
fn a_single_pass_told_not_to_resume_reads_the_disc_again() {
    for scope in [None, Some(&[(0u32, 4096u32)][..])] {
        let rip = Rip::of(whole_disc());
        let runs = [(0..4096, Finished), (1000..1008, Unreadable)];
        plant(&rip.disc, &rip.iso, (0xA1, 4096), Some(true), &runs);
        let (reader, reads) = recorded(0xB2, |_, _| None);
        let opts = MultipassOpts {
            resume_sweep: Some(false),
            ..image(0)
        };
        let r = rip.recover(opts, &mut Host::of(reader), scope, &NoopSink);
        let r = r.expect("a single pass");
        assert!(r.complete, "{scope:?}: {r:?}");
        assert_whole_disc_read(&reads);
        assert_eq!(marker_at(&rip.iso, 0), 0xB2);
    }
}

#[cfg(unix)]
#[test]
fn an_unreadable_mapfile_fails_the_run_before_the_image_is_touched() {
    let rip = Rip::of(whole_disc());
    std::fs::write(&rip.iso, vec![0xA1u8; 4096 * 2048]).unwrap();
    // A link to itself cannot be read by any user, yet can be removed.
    std::os::unix::fs::symlink(rip.map(), rip.map()).unwrap();
    let (reader, reads) = recorded(0xB2, |_, _| None);
    let sink = Log::default();
    let r = rip.try_rip(&image(3), reader, &sink);
    assert!(r.is_err(), "{r:?}");
    assert!(sink.milestones().is_empty());
    assert!(reads.lock().unwrap().is_empty());
    assert_eq!(marker_at(&rip.iso, 0), 0xA1);
}

// ── Stops ──

// engine_halt.rs: every production cancellation read goes through `EngineHalt::is_cancelled`.
// `recover`'s halt always carries the Sink probe (`with_sink`, or `with_watched_sink` under a
// run watcher), so a direct `sink.should_cancel()` only double-polls and bypasses the latch.
#[test]
fn recover_reads_cancellation_only_through_the_engine_halt() {
    let (src, entries) = (include_str!("multipass.rs"), include_str!("test_api.rs"));
    let (_, body) = src.split_once("pub(crate) fn recover(").unwrap();
    let (body, _) = body.split_once("\n}\n").expect("recover's body ends");
    assert!(body.contains("halt.is_cancelled()"), "the body parsed");
    assert!(!body.contains("should_cancel()"), "a direct sink read");
    for (entry, probe) in [
        ("pub fn multipass_rip(", ".with_watched_sink(sink)"),
        ("pub fn multipass_rip_with(", ".with_sink(sink)"),
        ("pub fn multipass_rip_staged(", ".with_watched_sink(sink)"),
    ] {
        let at = entries.split_once(entry).expect(entry).1;
        let call = at.split_once("recover(").expect("calls recover").0;
        assert!(call.contains(probe), "{entry} wires the Sink probe");
    }
    let plan = include_str!("plan.rs");
    let (before, _) = plan.split_once("crate::multipass::recover(").unwrap();
    let (_, halt) = before.rsplit_once("let eh = ").unwrap();
    assert!(halt.contains(".with_watched_sink(sink)"));
}

// Cancelled from the "pass N recovered" line, after damage was found: severity there was once
// hard-coded Clean.
#[test]
fn multipass_rip_cancelled_mid_loop_is_halted_and_never_reported_clean() {
    let sink = Log::cancelling("multipass_rip: pass ");
    let rip = Rip::of(test_disc(8192, vec![]));
    let r = rip.rip_to(&sink, image(5), one_heals_one_does_not());
    assert!(sink.did_fire(), "the cancel was never armed");
    assert!(r.halted && !r.complete, "{r:?}");
    assert_eq!(r.passes, 2, "the loop stops at its next cancel check");
    assert_eq!(r.unreadable_bytes, 0, "nothing was CONFIRMED lost");
    assert!(r.pending_bytes > 0, "fixture check: {r:?}");
    assert_eq!(r.severity, Cosmetic, "not Clean, nor damage not measured");
    assert!(!r.aborted_for_loss, "the gate is not reached when halted");
    assert!(r.main_lost_ms.is_nan(), "0.0 claims none was lost: {r:?}");
    assert_eq!(r.lost_bytes, r.pending_bytes, "{r:?}");
}

// Cancelled at the first tick of a perfect disc: what was not read is not damage.
#[test]
fn a_cancel_with_a_wide_pending_region_is_not_scored_from_it() {
    struct CancelAtOnce;
    impl Sink for CancelAtOnce {
        fn should_cancel(&self) -> bool {
            true
        }
    }
    let rip = Rip::of(test_disc(8192, vec![test_title(0, 8192)]));
    let r = rip.rip_to(&CancelAtOnce, image(5), clean(8192));
    assert!(r.halted);
    assert_eq!(r.unreadable_bytes, 0);
    let pending = r.pending_bytes / 2048;
    assert!(pending >= 500, "fixture check: enough to be Serious");
    assert_eq!(r.lost_bytes, 0, "unread is not lost: {r:?}");
    assert_eq!(r.severity, Cosmetic, "{r:?}");
}

#[test]
fn a_stop_that_lands_as_the_last_pass_ends_is_a_halted_result() {
    let sink = Log::cancelling("made no progress");
    let r = Rip::of(whole_disc()).rip_to(&sink, tolerant(titles(3)), never_heals());
    assert!(sink.did_fire(), "the run reached its exhaustion gate");
    assert!(r.halted, "{r:?}");
}

#[test]
fn a_stop_while_a_patch_pass_is_set_up_is_a_stop_not_a_failure() {
    for on_patch_failure in [OnPatchFailure::Fail, OnPatchFailure::Finish] {
        let (rip, sink) = (Rip::of(whole_disc()), Log::default());
        let op = rip.op.clone();
        let mut host = Host::of(never_heals()).before_patch(move || op.cancel());
        let opts = MultipassOpts {
            on_patch_failure,
            ..titles(3)
        };
        let r = rip.recover(opts, &mut host, None, &sink);
        let r = r.expect("a Stop is a result, not a failed pass");
        assert!(r.halted, "{r:?}");
        assert_eq!(r.passes, 1);
        assert!(r.good_bytes > 0);
        assert_eq!(r.unreadable_bytes, 0);
        let want = "start 1,done 1,patches 3,start 2,stopped 2";
        assert_eq!(sink.milestones().join(","), want, "{on_patch_failure:?}");
    }
}

// The Stop lands as the drive's reads fail, while a decrypting reader is built.
#[test]
fn a_stop_while_a_patch_reader_is_set_up_is_a_stop() {
    for on_patch_failure in [OnPatchFailure::Fail, OnPatchFailure::Finish] {
        let (mut rip, sink) = (Rip::of(css_disc()), Log::default());
        rip.job.raw = false;
        let op = rip.op.clone();
        let mut host = fails_in_patch(move || {
            op.cancel();
            dead_bus()
        });
        let opts = MultipassOpts {
            on_patch_failure,
            ..titles(3)
        };
        let r = rip.recover(opts, &mut host, None, &sink);
        let r = r.expect("a Stop is a result, not a failed pass");
        assert!(r.halted, "{on_patch_failure:?}: {r:?}");
        let last = sink.milestones().pop().unwrap();
        assert_eq!(last, "stopped 2", "{on_patch_failure:?}");
        assert_eq!(sink.patch_failures(), 0, "{on_patch_failure:?}");
    }
}

#[test]
fn a_stop_while_a_single_pass_is_set_up_is_a_stop() {
    let mut rip = Rip::of(css_disc());
    rip.job.raw = false;
    let op = rip.op.clone();
    let reader = marked(4096, 0, move |_, _| {
        op.cancel();
        Some(dead_bus())
    });
    let r = rip.recover(titles(0), &mut Host::of(reader), None, &NoopSink);
    assert!(matches!(r, Err(Error::Halted)), "{r:?}");
}

#[test]
fn a_stopped_staging_does_not_read_its_mapfile_back() {
    let rip = Rip::of(whole_disc());
    rip.op.cancel();
    let before = TITLES_READS.get();
    let mut host = Host::of(clean(4096));
    let r = rip.recover(titles(0), &mut host, Some(&[(0, 4096)]), &NoopSink);
    let r = r.expect("a Stop is a result");
    assert!(r.halted && !r.complete, "{r:?}");
    assert_eq!(TITLES_READS.get(), before);
}

// ── A patch pass that fails, or ends on a transport fault ──

// A transport fault is not an exhausted pass, and must not be reported as a cancel either.
#[test]
fn a_wedged_result_is_distinguishable_from_a_cancelled_one() {
    let sink = Log::default();
    let rip = Rip::of(test_disc(8192, vec![test_title(0, 8192)]));
    let r = rip.rip_to(&sink, image(5), wedges_in_patch(false));
    assert!(r.wedged, "a bridge crash must be reported as wedged");
    assert!(!r.halted, "nobody pressed Stop");
    assert!(!r.complete, "retryable damage is left");
    assert!(r.pending_bytes > 0, "a re-run has to retry them: {r:?}");
    assert_eq!(r.unreadable_bytes, 0, "nothing was CONFIRMED lost");
    sink.assert_logged(Level::Warn, "transport fault");
    assert_eq!(r.lost_bytes, r.pending_bytes, "{r:?}");
    assert!(r.main_lost_ms.is_nan(), "0.0 claims none was lost: {r:?}");
}

// The server's wedge policy: the wedged pass counts like any other, so the no-progress rule
// ends the passes and the run is not reported wedged.
#[test]
fn a_continue_after_wedge_policy_lets_the_no_progress_rule_decide() {
    let sink = Log::default();
    let opts = MultipassOpts {
        after_wedge: AfterWedge::Continue,
        ..image(5)
    };
    let rip = Rip::of(test_disc(8192, vec![test_title(0, 8192)]));
    let r = rip.rip_to(&sink, opts, wedges_in_patch(false));
    assert!(!r.wedged && !r.halted, "{r:?}");
    assert_eq!(sink.logged(Level::Warn, "transport fault"), 0);
    assert!(sink.milestones().contains(&"done 2 wedged".to_string()));
}

/// A raw rip of `whole_disc` whose first patch pass fails with `error`, and its map afterwards.
fn patch_failure_run(
    on_patch_failure: OnPatchFailure,
    error: fn() -> Error,
) -> (crate::Result<MultipassResult>, Log, MapStats) {
    let (rip, log) = (Rip::of(whole_disc()), Log::default());
    let opts = MultipassOpts {
        on_patch_failure,
        ..titles(3)
    };
    let r = rip.recover(opts, &mut fails_in_patch(error), None, &log);
    let stats = Mapfile::load(&rip.map()).unwrap().stats();
    (r, log, stats)
}

// A key stop, and another disc in the drive, must not end the passes in a promotion of this
// disc's damage.
#[test]
fn a_failed_patch_pass_fails_the_run_by_default_or_on_a_fatal_error() {
    let key_stop = || Error::WholeDiscKeyMissing;
    let other_disc = || Error::MapfileInvalid {
        kind: "disc-mismatch",
    };
    let by_default = MultipassOpts::default().on_patch_failure;
    for (case, policy, error) in [
        ("by default", by_default, key_stop as fn() -> Error),
        ("a key stop under Finish", OnPatchFailure::Finish, key_stop),
        (
            "another disc under Finish",
            OnPatchFailure::Finish,
            other_disc,
        ),
    ] {
        let (r, log, stats) = patch_failure_run(policy, error);
        let e = r.expect_err(case);
        assert_eq!(format!("{e:?}"), format!("{:?}", error()), "{case}");
        assert_eq!(log.patch_failures(), 0, "{case}");
        assert_eq!(stats.bytes_unreadable, 0, "{case}");
        assert!(stats.bytes_retryable > 0, "{case}");
    }
}

#[test]
fn a_failed_patch_pass_finishes_the_run_under_the_finish_policy() {
    let (r, log, _) = patch_failure_run(OnPatchFailure::Finish, || Error::SourceTerminated);
    let r = r.expect("Finish ends the passes and reports what was read");
    assert_eq!(r.passes, 1, "{r:?}");
    assert!(r.aborted_for_loss && r.unreadable_bytes == 0, "{r:?}");
    assert!(r.pending_bytes > 0, "{r:?}");
    assert_eq!(log.patch_failures(), 1);
}

// A patch pass whose output hung: the mapfile on that output is not read again, so the loss
// is unmeasured, the run aborts and the damage stays retryable.
#[test]
fn a_hung_output_ends_the_run_without_reading_its_mapfile() {
    let (r, log, stats) = patch_failure_run(OnPatchFailure::Finish, || Error::PipelineJoinTimeout);
    let r = r.expect("Finish reports a result");
    assert!(r.main_lost_ms.is_nan() && r.aborted_for_loss, "{r:?}");
    assert!(r.pending_bytes > 0 && r.unreadable_bytes == 0, "{r:?}");
    assert_eq!(stats.bytes_unreadable, 0);
    assert!(stats.bytes_retryable > 0);
    assert_eq!(r.lost_bytes, stats.bytes_retryable, "{r:?}");
    assert_eq!(log.patch_failures(), 1);
}

// The output hangs as a retry pass that failed ends: its mapfile is not read again.
#[test]
fn a_hung_output_beside_a_failed_retry_pass_is_not_read_again() {
    let (rip, log) = (Rip::of(whole_disc()), Log::default());
    let mut host = fails_in_patch(|| Error::SourceTerminated).before_patch(|| {
        crate::recovery::TEARDOWN_ERROR.set(Some(|| Error::PipelineJoinTimeout));
    });
    let opts = MultipassOpts {
        on_patch_failure: OnPatchFailure::Finish,
        ..titles(3)
    };
    let r = rip.recover(opts, &mut host, None, &log);
    crate::recovery::TEARDOWN_ERROR.set(None);
    let r = r.expect("Finish reports a result");
    assert!(r.main_lost_ms.is_nan() && r.aborted_for_loss, "{r:?}");
    let seen = log.milestones();
    assert!(seen.contains(&"unmeasured".to_string()), "{seen:?}");
    assert!(!seen.iter().any(|m| m.starts_with("promoted")), "{seen:?}");
}

/// A finish-policy run on a CSS disc whose drive fails with `error` once a retry pass starts:
/// its decrypting reader reads the UDF as that pass is set up.
fn setup_fault_run(
    after_wedge: AfterWedge,
    error: fn() -> Error,
) -> (MultipassResult, usize, MapStats) {
    let (mut rip, log) = (Rip::of(css_disc()), Log::default());
    rip.job.raw = false;
    let opts = MultipassOpts {
        on_patch_failure: OnPatchFailure::Finish,
        after_wedge,
        ..titles(3)
    };
    let r = rip.recover(opts, &mut fails_in_patch(error), None, &log);
    let stats = Mapfile::load(&rip.map()).unwrap().stats();
    let r = r.expect("Finish reports a result");
    (r, log.patch_failures(), stats)
}

fn no_disc() -> Error {
    Error::ScsiError {
        opcode: libfreemkv::scsi::SCSI_READ_10,
        status: libfreemkv::scsi::SCSI_STATUS_CHECK_CONDITION,
        sense: Some(libfreemkv::scsi::ScsiSense {
            sense_key: libfreemkv::scsi::SENSE_KEY_NOT_READY,
            asc: 0x3A,
            ascq: 0,
        }),
    }
}

// A drive that vanished fails its reads with an OS error.
fn gone_drive() -> Error {
    Error::IoError {
        source: std::io::Error::from_raw_os_error(19),
    }
}

#[test]
fn a_drive_fault_as_a_patch_pass_starts_ends_the_run_wedged() {
    for (case, error) in [
        ("a dead bus", dead_bus as fn() -> Error),
        ("no disc", no_disc),
        ("a vanished drive", gone_drive),
    ] {
        let (r, failed, stats) = setup_fault_run(AfterWedge::Stop, error);
        assert!(r.wedged && !r.aborted_for_loss, "{case}: {r:?}");
        assert!(!r.complete && r.pending_bytes > 0, "{case}: {r:?}");
        assert_eq!((r.passes, failed), (1, 1), "{case}");
        assert_eq!(stats.bytes_unreadable, 0, "{case}");
        assert!(stats.bytes_retryable > 0, "{case}");
    }
}

#[test]
fn a_continue_policy_finishes_a_dead_bus_at_pass_setup() {
    let (r, failed, _) = setup_fault_run(AfterWedge::Continue, dead_bus);
    assert!(!r.wedged && r.aborted_for_loss, "{r:?}");
    assert!(r.unreadable_bytes == 0 && r.pending_bytes > 0, "{r:?}");
    assert_eq!(failed, 1);
}

// A local I/O error is the image's or the map's, not the drive's: here the image is a
// directory by the time the retry pass opens it.
#[test]
fn an_image_that_cannot_be_opened_for_a_retry_pass_is_not_a_wedge() {
    let (rip, log) = (Rip::of(whole_disc()), Log::default());
    let mut host = Host::of(never_heals()).before_patch(to_directory(rip.iso.clone()));
    let opts = MultipassOpts {
        on_patch_failure: OnPatchFailure::Finish,
        after_wedge: AfterWedge::Stop,
        ..titles(3)
    };
    let r = rip.recover(opts, &mut host, None, &log);
    let r = r.expect("Finish reports a result");
    assert!(!r.wedged, "{r:?}");
    assert_eq!(log.patch_failures(), 1);
}

// ── A sweep that loses the transport ──

#[test]
fn the_default_host_never_recovers_a_transport() {
    let mut r = clean(1);
    assert!(!ReaderHost(&mut r).recover_transport(1, &Error::Halted));
}

// A host that brings the transport back each time gets exactly `max_sweep_attempts` sweeps,
// then the run fails with the last fault.
#[test]
fn sweep_attempts_stop_at_the_configured_cap() {
    for error in [dead_bus as fn() -> Error, || lost_bridge(0)] {
        for (cap, attempts) in [(0, 1), (1, 1), (2, 2), (3, 3)] {
            let mut host = Host::of(marked(4096, 0, move |_, _| Some(error()))).when_lost(|| true);
            let opts = MultipassOpts {
                max_sweep_attempts: cap,
                ..titles(2)
            };
            let r = Rip::of(whole_disc()).recover(opts, &mut host, None, &NoopSink);
            assert!(r.is_err_and(|e| e.is_scsi_transport_failure()), "cap {cap}");
            let want: Vec<u32> = (1..=attempts).collect();
            assert_eq!(host.lost, want, "cap {cap}");
        }
    }
}

// Two sweep attempts of a 256-sector disc image, the transport back each time.
fn twice() -> MultipassOpts {
    MultipassOpts {
        max_sweep_attempts: 2,
        ..image(2)
    }
}

// The host is asked to recover the drive for the drive's own fault, and never once stopped.
#[test]
fn only_the_drives_own_fault_asks_the_host_to_recover_it() {
    let key_stop = || Error::WholeDiscKeyMissing;
    for (case, error, image_fails, asked) in [
        (
            "a vanished drive",
            Some(gone_drive as fn() -> Error),
            false,
            2,
        ),
        ("the image's I/O error", None, true, 0),
        ("a hard read failure", Some(key_stop), false, 0),
    ] {
        let rip = Rip::of(test_disc(256, vec![]));
        if image_fails {
            // The image cannot be created: its path is a folder.
            std::fs::create_dir(&rip.iso).unwrap();
        }
        let reader = marked(256, 0, move |_, _| error.map(|e| e()));
        let mut host = Host::of(reader).when_lost(|| true);
        let e = rip.recover(twice(), &mut host, None, &NoopSink);
        let e = e.expect_err(case);
        let io = matches!(e, Error::IoError { .. });
        assert_eq!(io, case != "a hard read failure", "{case}: {e:?}");
        assert_eq!(host.lost.len(), asked, "{case}");
    }
}

#[test]
fn a_stopped_run_does_not_ask_the_host_to_recover_the_transport() {
    let rip = Rip::of(test_disc(256, vec![]));
    // A Stop pressed while the bus is dead.
    let op = rip.op.clone();
    let reader = marked(256, 0, move |_, _| {
        op.cancel();
        Some(dead_bus())
    });
    let mut host = Host::of(reader).when_lost(|| true);
    let r = rip.recover(twice(), &mut host, None, &NoopSink);
    assert!(r.as_ref().is_ok_and(|r| r.halted && !r.complete), "{r:?}");
    assert!(host.lost.is_empty());
}

#[test]
fn a_stop_during_a_transport_recovery_is_a_stop() {
    for back in [false, true] {
        let rip = Rip::of(test_disc(256, vec![]));
        let op = rip.op.clone();
        let reader = marked(256, 0, |_, _| Some(dead_bus()));
        let mut host = Host::of(reader).when_lost(move || {
            op.cancel();
            back
        });
        let opts = MultipassOpts {
            max_sweep_attempts: 1,
            ..twice()
        };
        let r = rip.recover(opts, &mut host, None, &NoopSink);
        assert!(matches!(r, Err(Error::Halted)), "{back}: {r:?}");
    }
}

// The bus dies while the output hangs: whichever error wins, the output is not swept again.
#[test]
fn a_hung_output_is_not_swept_again_after_a_lost_bus() {
    let rip = Rip::of(whole_disc());
    let halt = crate::EngineHalt::new(&rip.op, None);
    let mut host = Host::of(marked(4096, 0, |_, _| Some(dead_bus()))).when_lost(|| true);
    crate::recovery::TEARDOWN_ERROR.set(Some(|| Error::PipelineJoinTimeout));
    let opts = MultipassOpts {
        is_iso_output: false,
        ..twice()
    };
    let r = rip.recover_under(&halt, opts, &mut host, None, &NoopSink);
    crate::recovery::TEARDOWN_ERROR.set(None);
    assert!(r.is_err(), "{r:?}");
    assert!(host.lost.is_empty());
    assert!(halt.output_hung());
}

/// A drive marked 0xC2 whose bus is dead for any read past sector `dies_at`, until the host
/// recovers it; and the sectors read since.
fn loses_the_bus(dies_at: u32) -> (Host<impl SectorSource>, Reads) {
    let (reads, back) = (Reads::default(), Arc::new(AtomicBool::new(false)));
    let (log, alive) = (reads.clone(), back.clone());
    let reader = marked(4096, 0xC2, move |lba, count| {
        let end = lba + u32::from(count);
        if !alive.load(Ordering::SeqCst) && end > dies_at {
            return Some(dead_bus());
        }
        log.lock().unwrap().extend(lba..end);
        None
    });
    let first = reads.clone();
    let host = Host::of(reader).when_lost(move || {
        back.store(true, Ordering::SeqCst);
        first.lock().unwrap().clear();
        true
    });
    (host, reads)
}

fn swept_twice(resume_sweep: Option<bool>) -> MultipassOpts {
    MultipassOpts {
        max_sweep_attempts: 2,
        resume_sweep,
        ..image(1)
    }
}

// Building a CSS reader reads the disc before the old map is removed: the bus is lost there.
#[test]
fn a_fresh_sweep_retried_before_it_replaced_the_old_map_stays_fresh() {
    for (resume, old) in [(Some(false), Some(false)), (None, None)] {
        let mut rip = Rip::of(css_disc());
        rip.job.raw = false;
        finished_image(&rip, old);
        let (mut host, reads) = loses_the_bus(0);
        let r = rip.recover(swept_twice(resume), &mut host, None, &NoopSink);
        let r = r.expect("the second attempt finishes");
        assert_eq!(host.lost, [1], "fixture check: the bus was lost");
        assert_whole_disc_read(&reads);
        assert_eq!(marker_at(&rip.iso, 3000), 0xC2);
        assert!(r.complete, "{r:?}");
    }
}

#[test]
fn a_sweep_retried_after_a_bus_loss_resumes_what_it_read() {
    for old in [false, true] {
        let rip = Rip::of(whole_disc());
        if old {
            finished_image(&rip, Some(true));
        }
        let (mut host, reads) = loses_the_bus(2000);
        let r = rip.recover(swept_twice(Some(false)), &mut host, None, &NoopSink);
        let r = r.expect("the second attempt finishes");
        assert_eq!(host.lost, [1], "fixture check: the bus was lost");
        assert!(r.complete, "{r:?}");
        let reads = reads.lock().unwrap();
        assert!(!reads.is_empty());
        assert!(reads.iter().all(|&l| l > 1000), "attempt 2 started over");
        assert_eq!(marker_at(&rip.iso, 0), 0xC2);
    }
}

/// A run that loses the bus past `dies_at`, whose map cannot be examined afterwards: a link to
/// itself stands in its place, and the map aside. `passing`: it is back when the reader is next
/// asked for. `stop`: a Stop lands while the host brings the drive back.
#[cfg(unix)]
fn rip_losing_the_map(
    rip: &Rip,
    dies_at: u32,
    (passing, stop): (bool, bool),
) -> (crate::Result<MultipassResult>, PathBuf) {
    let (map, aside) = (rip.map(), rip.map().with_extension("aside"));
    let (mut host, _) = loses_the_bus(dies_at);
    let (at, to, op) = (map.clone(), aside.clone(), rip.op.clone());
    let mut recovered = host.on_lost;
    host.on_lost = Box::new(move || {
        std::fs::rename(&at, &to).unwrap();
        std::os::unix::fs::symlink(&at, &at).unwrap();
        if stop {
            op.cancel();
        }
        recovered()
    });
    let back = aside.clone();
    host.on_reader = Box::new(move || {
        if passing && back.exists() {
            std::fs::remove_file(&map).unwrap();
            std::fs::rename(&back, &map).unwrap();
        }
    });
    let r = rip.recover(swept_twice(None), &mut host, None, &NoopSink);
    assert_eq!(host.lost, [1], "fixture check: the bus was lost");
    (r, aside)
}

#[cfg(unix)]
#[test]
fn a_retry_whose_mapfile_cannot_be_examined_keeps_the_image() {
    let rip = Rip::of(whole_disc());
    let (r, aside) = rip_losing_the_map(&rip, 2000, (false, false));
    assert!(matches!(r, Err(Error::IoError { .. })), "{r:?}");
    assert_eq!(marker_at(&rip.iso, 0), 0xC2);
    std::fs::rename(&aside, rip.map()).unwrap();
    assert!(Mapfile::load(&rip.map()).unwrap().stats().bytes_good > 0);
}

// With an earlier map, a failed stat cannot show whether the fresh sweep replaced it.
#[cfg(unix)]
#[test]
fn a_retry_that_cannot_tell_an_old_mapfile_from_its_own_keeps_the_image() {
    let mut rip = Rip::of(css_disc());
    rip.job.raw = false;
    finished_image(&rip, None);
    let (r, _) = rip_losing_the_map(&rip, 0, (true, false));
    assert!(matches!(r, Err(Error::IoError { .. })), "{r:?}");
    assert_eq!(marker_at(&rip.iso, 3000), 0xA1);
}

// A Stop while the host brings the drive back ends the run as a Stop, whatever the map answers.
#[cfg(unix)]
#[test]
fn a_stop_while_the_drive_comes_back_is_a_stop_though_the_mapfile_cannot_be_examined() {
    let (r, _) = rip_losing_the_map(&Rip::of(whole_disc()), 2000, (false, true));
    assert!(matches!(r, Err(Error::Halted)), "{r:?}");
}

// ── What a run with no verdict, or a single pass, reports of its damage ──

// A plain copy aborts at its first read error, so a single pass reports damage only when it
// resumes an image that already holds some: 0.0 ms would claim it measured the loss.
#[test]
fn a_single_pass_over_recorded_damage_is_neither_timed_nor_clean() {
    for (case, damaged) in [("8 sectors", 8 * 2048), ("less than a sector", 512)] {
        let rip = Rip::of(whole_disc());
        plant(&rip.disc, &rip.iso, (0, 4096), None, &[(0..4096, Finished)]);
        edit_map(&rip.map(), |map| {
            map.record(1000 * 2048, damaged, Unreadable).unwrap();
        });
        let r = rip.rip(image(0), clean(4096));
        assert_eq!(r.passes, 1, "{case}");
        assert_eq!(r.unreadable_bytes + r.pending_bytes, damaged, "{case}");
        assert_eq!(r.lost_bytes, damaged, "{case}");
        assert!(r.main_lost_ms.is_nan(), "{case}: {r:?}");
        // By its sectors: not Clean, and not raised by the unmeasured time.
        assert_eq!(r.severity, Cosmetic, "{case}");
        assert!(!r.aborted_for_loss && !r.complete, "{case}: {r:?}");
    }
}

// `opts` over an earlier raw image of `whole_disc`, every sector of the disc readable.
fn rerun(runs: Runs<'_>, blanked: u64, opts: MultipassOpts, stopped: bool) -> MultipassResult {
    let rip = Rip::of(whole_disc()).planted(runs);
    edit_map(&rip.map(), |map| map.add_blanked(blanked));
    if stopped {
        rip.op.cancel();
    }
    let r = rip.recover(opts, &mut Host::of(clean(4096)), None, &NoopSink);
    let r = r.expect("a result");
    assert_eq!(r.halted, stopped, "{r:?}");
    r
}

// A run with no verdict counts the damage on record: all of it, and never the unread rest.
#[test]
fn a_run_without_a_verdict_counts_its_recorded_damage() {
    for (max_passes, stopped, read) in [
        (3, true, 2000),
        (0, true, 2000),
        (0, false, 4096),
        (0, true, 4096),
    ] {
        let runs = [(0..read, Finished), (1000..1008, NonTrimmed)];
        let r = rerun(&runs, 0, image(max_passes), stopped);
        assert_eq!(r.lost_bytes, 8 * 2048, "{r:?}");
    }
}

// A stopped run rates all the damage it found, the part still retryable included.
#[test]
fn a_stopped_run_scores_its_retryable_damage() {
    for max_passes in [3, 0] {
        let runs = [(0..2000, Finished), (1000..1600, NonTrimmed)];
        let r = rerun(&runs, 0, image(max_passes), true);
        assert_eq!(r.severity, Serious, "{r:?}");
        assert_eq!(r.lost_bytes, 600 * 2048, "{r:?}");
    }
}

// A stopped run rates the data it could not decrypt, though no range is damaged.
#[test]
fn a_stopped_run_scores_its_undecryptable_units() {
    for (max_passes, read) in [(3, 4096), (3, 2000), (0, 2000)] {
        let r = rerun(&[(0..read, Finished)], 1000, image(max_passes), true);
        assert_eq!(r.severity, Serious, "{r:?}");
        assert!(r.main_lost_ms.is_nan(), "{r:?}");
        assert_eq!(r.lost_bytes, 0, "{r:?}");
    }
}

// Where undecryptable units lie is not recorded, so no run may answer "0 ms lost" beside them.
#[test]
fn undecryptable_units_are_never_reported_as_no_loss() {
    for max_passes in [0, 2] {
        let r = rerun(&[(0..4096, Finished)], 200, image(max_passes), false);
        assert!(r.main_lost_ms.is_nan(), "max_passes {max_passes}: {r:?}");
        assert_eq!(r.lost_bytes, 0, "{r:?}");
        assert!(!r.aborted_for_loss && !r.complete, "{r:?}");
        assert_eq!(r.severity, Serious, "{r:?}");
    }
}

// A loss that can be timed stays timed beside undecryptable units.
#[test]
fn a_timed_loss_stays_timed_beside_undecryptable_units() {
    let runs = [(0..4096, Finished), (1000..1001, NonTrimmed)];
    let rip = Rip::of(whole_disc()).planted(&runs);
    edit_map(&rip.map(), |map| map.add_blanked(200));
    let r = rip.rip(tolerant(titles(1)), never_heals());
    assert!(r.main_lost_ms.is_finite() && r.main_lost_ms > 0.0, "{r:?}");
    assert!(!r.aborted_for_loss, "{r:?}");
}

#[test]
fn a_wedged_run_scores_its_retryable_damage() {
    let damage = 600 * 2048;
    let halt = crate::EngineHalt::new(&Halt::new(), None);
    halt.note_retryable(damage);
    let last = MapStats {
        bytes_pending: damage,
        ..MapStats::default()
    };
    let r = cut_short(&NoopSink, &halt, 1, &last, true);
    assert_eq!(r.severity, Serious, "{r:?}");
}

#[test]
fn a_wedged_run_scores_its_undecryptable_units() {
    let runs = [(0..8192, Finished), (4000..4001, NonTrimmed)];
    let rip = Rip::of(test_disc(8192, vec![test_title(0, 8192)])).planted(&runs);
    edit_map(&rip.map(), |map| map.add_blanked(1000));
    let r = rip.rip(image(1), wedges_in_patch(true));
    assert!(r.wedged, "{r:?}");
    assert_eq!(r.severity, Serious, "{r:?}");
}

// The units a retry pass blanked and saved count, though the pass then failed.
#[test]
fn a_failed_retry_pass_still_reports_the_units_it_blanked() {
    let runs = [
        (0..4096, Finished),
        (1000..1064, NonTrimmed),
        (3000..3001, NonTrimmed),
    ];
    let rip = Rip::of(whole_disc()).planted(&runs);
    // The source ends for good at sector 3000.
    let mut host = Host::of(marked(4096, 0, |lba, count| {
        (lba <= 3000 && 3000 < lba + u32::from(count)).then_some(Error::SourceTerminated)
    }));
    let opts = MultipassOpts {
        on_patch_failure: OnPatchFailure::Finish,
        ..image(2)
    };
    let sink = Log::default();
    let halt = crate::EngineHalt::new(&rip.op, None).with_sink(&sink);
    crate::recovery::FIRST_BLANKED.set(400);
    let r = rip.recover_under(&halt, opts, &mut host, None, &sink);
    crate::recovery::FIRST_BLANKED.set(0);
    let r = r.expect("Finish reports a result");
    assert_eq!(r.passes, 1, "{r:?}");
    assert_eq!(r.severity, Serious, "{r:?}");
    sink.assert_logged(Level::Warn, "could not be decrypted");
}

// ── A run over part of the disc ──

const SCOPE: Option<&[(u32, u32)]> = Some(&[(0, 20)]);

// Two titles that each miss 300 sectors outside a staged scope: both paths count 600.
#[test]
fn what_titles_miss_outside_a_scope_is_summed_on_every_path() {
    for max_passes in [0, 1] {
        let two = vec![test_title(0, 310), test_title(1000, 310)];
        let mut rip = Rip::of(test_disc(4096, two));
        rip.job.selection = crate::Selection::Titles(vec![0, 1]);
        let scope = Some(&[(0, 10), (1000, 10)][..]);
        let mut host = Host::of(clean(4096));
        let r = rip.recover(titles(max_passes), &mut host, scope, &NoopSink);
        let r = r.expect("a staging");
        assert!(!r.complete, "{r:?}");
        assert_eq!(r.severity, Serious, "max_passes {max_passes}: {r:?}");
    }
}

// A scoped run is scored by its scope's bad sectors and what its titles miss outside, each
// sector once.
#[test]
fn a_scoped_runs_severity_counts_each_bad_sector_once() {
    type Case = (
        &'static str,
        &'static [(u32, u32)],
        Option<u32>,
        bool,
        DamageSeverity,
    );
    let cases: [Case; 4] = [
        (
            "499 missing + 1 bad outside the title",
            &[(10, 509)],
            Some(5),
            true,
            Serious,
        ),
        (
            "498 missing + 1 bad of the title",
            &[(10, 508)],
            Some(12),
            true,
            Moderate,
        ),
        (
            "300 missing, shared by two titles",
            &[(10, 310), (15, 305)],
            None,
            true,
            Moderate,
        ),
        (
            "a whole-disc pass, its own damage",
            &[(10, 509)],
            Some(5),
            false,
            Cosmetic,
        ),
    ];
    for (case, extents, bad, scoped, severity) in cases {
        for max_passes in [0, 1] {
            let picked = extents.iter().map(|&(lba, n)| test_title(lba, n)).collect();
            let mut runs = vec![(0..if scoped { 20 } else { 4096 }, Finished)];
            runs.extend(bad.map(|lba| (lba.into()..u64::from(lba) + 1, NonTrimmed)));
            let mut rip = Rip::of(test_disc(4096, picked)).planted(&runs);
            rip.job.selection = crate::Selection::Titles((0..extents.len()).collect());
            let times = if bad.is_some() { u32::MAX } else { 0 };
            let reader = marked(4096, 0, heals_after(bad.unwrap_or(0), times));
            let r = rip.staged(titles(max_passes), reader, SCOPE.filter(|_| scoped));
            assert_eq!(r.severity, severity, "{case}, {max_passes}: {r:?}");
            assert!(!r.complete, "{case}, {max_passes}: {r:?}");
        }
    }
}

// Damage of 600 sectors outside the scope counts for a disc image, and for a title with no
// extents to place it by.
#[test]
fn a_scoped_run_is_scored_by_damage_outside_its_scope_it_cannot_rule_out() {
    let runs = [(0..4096, Finished), (1000..1600, NonTrimmed)];
    let rip = Rip::of(test_disc(4096, vec![test_title(0, 20)])).planted(&runs);
    let r = rip.staged(image(1), clean(4096), SCOPE);
    assert_eq!(r.severity, Serious, "{r:?}");

    for max_passes in [0, 1] {
        let rip = Rip::of(test_disc(4096, vec![DiscTitle::empty()])).planted(&runs);
        // A tolerance, so that the unmeasured loss does not abort: an abort is Serious anyway.
        let r = rip.staged(tolerant(titles(max_passes)), clean(4096), SCOPE);
        assert!(!r.aborted_for_loss && !r.complete, "{max_passes}: {r:?}");
        assert!(r.main_lost_ms.is_nan(), "{max_passes}: {r:?}");
        assert_eq!(r.severity, Serious, "{max_passes}: {r:?}");
    }
}

// A staged single pass that cannot load its mapfile to check the titles says why.
#[test]
fn a_staged_single_pass_says_why_its_titles_cannot_be_checked() {
    let rip = Rip::of(whole_disc());
    // The units line follows the pass's last save.
    let sink = Log::on("could not be decrypted", to_directory(rip.map()));
    let halt = crate::EngineHalt::new(&rip.op, None).with_sink(&sink);
    crate::recovery::FIRST_BLANKED.set(1);
    let (mut host, scope) = (Host::of(clean(4096)), Some(&[(0, 4096)][..]));
    let r = rip.recover_under(&halt, titles(0), &mut host, scope, &sink);
    crate::recovery::FIRST_BLANKED.set(0);
    let r = r.expect("an unreadable mapfile is not an Err");
    assert!(sink.did_fire(), "the sabotage never ran");
    assert!(!r.complete, "{r:?}");
    assert!(sink.milestones().is_empty());
    sink.assert_logged(Level::Error, "mapfile could not be loaded");
}

// A staged single pass that read everything, but cannot load its mapfile back, is not rated Clean.
#[test]
fn a_staged_single_pass_that_cannot_be_checked_is_not_clean() {
    use crate::recovery::mapfile::ENTRY_CAP;
    let rip = Rip::of(whole_disc());
    // No mapfile is there yet: the only load of one that exists is the check after the pass.
    ENTRY_CAP.set(Some(0));
    let (mut host, scope) = (Host::of(clean(4096)), Some(&[(0, 4096)][..]));
    let r = rip.recover(titles(0), &mut host, scope, &NoopSink);
    ENTRY_CAP.set(None);
    let r = r.expect("an unreadable mapfile is not an Err");
    assert_eq!((r.unreadable_bytes, r.pending_bytes), (0, 0), "{r:?}");
    assert!(!r.complete, "{r:?}");
    assert_eq!(r.severity, Cosmetic, "{r:?}");
    assert!(r.main_lost_ms.is_nan(), "{r:?}");
}
