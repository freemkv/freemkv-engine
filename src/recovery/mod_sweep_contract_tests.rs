use super::*;
use libfreemkv::disc::DiscRegion;
use libfreemkv::{ContentFormat, Disc, DiscFormat};

type FailAt = Box<dyn FnMut(u32) -> Option<Error> + Send>;

// A reader that fills every sector with 0xAA unless `fail` answers an error for the
// batch starting at that LBA; records every `SET CD SPEED`.
struct Reader {
    sectors: u32,
    fail: FailAt,
    speeds: Vec<u16>,
}

impl SectorSource for Reader {
    fn read_sectors(&mut self, lba: u32, count: u16, buf: &mut [u8], _: bool) -> Result<usize> {
        if let Some(e) = (self.fail)(lba) {
            return Err(e);
        }
        let n = count as usize * 2048;
        buf[..n].fill(0xAA);
        Ok(n)
    }
    fn capacity_sectors(&self) -> u32 {
        self.sectors
    }
    fn set_speed(&mut self, kbs: u16) {
        self.speeds.push(kbs);
    }
}

fn reader(sectors: u32, fail: impl FnMut(u32) -> Option<Error> + Send + 'static) -> Reader {
    Reader {
        sectors,
        fail: Box::new(fail),
        speeds: Vec::new(),
    }
}

pub(super) fn disc(sectors: u32) -> Disc {
    Disc {
        volume_id: "SWEEPCONTRACT".into(),
        meta_title: None,
        format: DiscFormat::Uhd,
        capacity_sectors: sectors,
        capacity_bytes: sectors as u64 * 2048,
        layers: 1,
        titles: Vec::new(),
        region: DiscRegion::Free,
        aacs: None,
        css: None,
        encrypted: false,
        aacs_error: None,
        css_error: None,
        layer_map: None,
        content_format: ContentFormat::BdTs,
    }
}

#[derive(Clone, Default)]
struct LogBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
impl std::io::Write for LogBuf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// The text `f` logs on this thread.
pub(super) fn logged(f: impl FnOnce()) -> String {
    use tracing_subscriber::layer::SubscriberExt as _;
    // A second live dispatcher keeps callsite interest from being cached as `never`.
    let _second = tracing::Dispatch::new(tracing_subscriber::registry());
    let buf = LogBuf::default();
    let sink = buf.clone();
    let layer = tracing_subscriber::fmt::layer()
        .with_writer(move || sink.clone())
        .with_ansi(false);
    tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), f);
    let bytes = buf.0.lock().unwrap().clone();
    String::from_utf8(bytes).unwrap()
}

fn opts(resume: bool, skip_on_error: bool) -> SweepOptions<'static> {
    SweepOptions {
        resume,
        skip_on_error,
        ..Default::default()
    }
}

// R10: only a corrupt mapfile (InvalidData) downgrades a resume to a fresh sweep. An
// unreadable one (a directory in its place here, read as EISDIR even by root; EACCES or
// EIO on a flaky mount) must fail the pass, not be deleted along with a truncated ISO.
#[cfg(unix)]
#[test]
fn a_resume_whose_mapfile_cannot_be_read_fails_instead_of_starting_over() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("ioerr.iso");
    let sectors = 500u32;
    let total = sectors as u64 * 2048;
    let d = disc(sectors);
    let mf = d.mapfile_for(&iso);
    std::fs::write(&iso, vec![0x5Au8; total as usize]).unwrap();
    std::fs::create_dir(&mf).unwrap();
    std::fs::write(mf.join("keep"), b"x").unwrap();

    let r = sweep(&d, &mut reader(sectors, |_| None), &iso, &opts(true, true));
    assert!(
        r.is_err(),
        "an unreadable mapfile must fail the resume: {r:?}"
    );
    assert!(mf.exists(), "the unreadable mapfile must not be deleted");
    let img = std::fs::read(&iso).unwrap();
    assert_eq!(img.len() as u64, total, "the ISO must not be truncated");
    assert!(
        img.iter().all(|&b| b == 0x5A),
        "the ISO must not be rewritten"
    );
}

// R6: a Stop that lands mid-read comes back from the drive as `Error::Halted`. That
// is a stop, not damage: no zero-fill, no NonTrimmed, no drop to minimum speed, and
// the pass ends halted (not `Err(Halted)`) whether or not it skips errors.
#[test]
fn a_read_the_stop_interrupts_is_a_stop_not_damage() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    for skip_on_error in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let iso = dir.path().join("stop.iso");
        let sectors = 4096u32;
        let d = disc(sectors);
        let flag = Arc::new(AtomicBool::new(false));
        let raised = flag.clone();
        let mut r = reader(sectors, move |lba| {
            (lba >= 1024).then(|| {
                raised.store(true, Ordering::SeqCst);
                Error::Halted
            })
        });
        let mut o = opts(false, skip_on_error);
        o.halt = Some(flag);
        o.batch_sectors = Some(32); // 1024 is a batch boundary in both modes
        let res = sweep(&d, &mut r, &iso, &o);
        let res = res.unwrap_or_else(|e| panic!("skip={skip_on_error}: a stop is not Err: {e:?}"));
        assert!(res.halted, "skip={skip_on_error}: the pass must end halted");
        assert!(
            !r.speeds.contains(&0),
            "skip={skip_on_error}: a stop is not a damage zone"
        );
        let map = mapfile::Mapfile::load(&d.mapfile_for(&iso)).unwrap();
        assert!(
            map.ranges_with(&mapfile::damage_sector_statuses())
                .is_empty(),
            "skip={skip_on_error}: the stop was recorded as damage"
        );
        assert_eq!(
            map.ranges_with(&[mapfile::SectorStatus::NonTried]),
            vec![(1024 * 2048, (sectors as u64 - 1024) * 2048)],
            "skip={skip_on_error}: everything from the interrupted read on stays NonTried"
        );
    }
}

// Every tick a sweep reports, in order.
#[derive(Default)]
struct Ticks(std::sync::Mutex<Vec<libfreemkv::progress::PassProgress>>);

impl libfreemkv::Events for Ticks {
    fn event(&self, e: &libfreemkv::Event<'_>) {
        if let libfreemkv::Event::Pass(p) = e {
            self.0.lock().unwrap().push((*p).clone());
        }
    }
}

// R4: `work_done / work_total` is the pass's own 0..=100% — a scoped (MKV-staging)
// sweep's bar runs over its scope, not the absolute disc position.
#[test]
fn a_scoped_sweep_s_bar_runs_from_zero_to_its_scope() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("scoped.iso");
    let d = disc(8192);
    let ticks = Ticks::default();
    let mut o = opts(false, true);
    o.progress = Some(&ticks);
    sweep_scoped(&d, &mut reader(8192, |_| None), &iso, &o, &[(4096, 2048)]).unwrap();
    let t = ticks.0.lock().unwrap();
    let scope = 2048 * 2048;
    assert!(
        t.iter().all(|p| p.work_total == scope),
        "the bar's total is the scope"
    );
    assert!(
        t[0].work_done <= 64 * 2048,
        "starts at 0, not the scope's disc offset: {}",
        t[0].work_done
    );
    assert_eq!(
        t.last().unwrap().work_done,
        scope,
        "a finished pass ends at 100%"
    );
}

// R8: a resumed sweep's first ticks (before any consumer snapshot) start from what the
// mapfile already holds, not from zero.
#[test]
fn a_resumed_sweep_s_first_tick_counts_the_prior_progress() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("resume.iso");
    let sectors = 8192u32;
    let total = sectors as u64 * 2048;
    let d = disc(sectors);
    std::fs::write(&iso, vec![0xAAu8; total as usize]).unwrap();
    {
        let mut m = mapfile::Mapfile::create(&d.mapfile_for(&iso), total, "t").unwrap();
        m.record(0, total / 2, mapfile::SectorStatus::Finished)
            .unwrap();
        m.flush().unwrap();
    }
    let ticks = Ticks::default();
    let mut o = opts(true, true);
    o.progress = Some(&ticks);
    sweep(&d, &mut reader(sectors, |_| None), &iso, &o).unwrap();
    let first = ticks.0.lock().unwrap()[0].clone();
    assert!(
        first.bytes_good_total >= total / 2,
        "first tick claims {} good; the mapfile already held {}",
        first.bytes_good_total,
        total / 2
    );
    assert!(
        first.bytes_pending_total <= total / 2,
        "pending {}",
        first.bytes_pending_total
    );
    assert!(
        first.work_done >= total / 2,
        "the bar restarts at 0: {}",
        first.work_done
    );
}

// R12: the reporter is a UI tick, throttled like patch's; not one call per batch.
#[test]
fn a_sweep_reports_progress_at_a_tick_not_per_batch() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("tick.iso");
    let sectors = 32 * 4000;
    let ticks = Ticks::default();
    let mut o = opts(false, true);
    o.progress = Some(&ticks);
    o.batch_sectors = Some(32);
    let t0 = std::time::Instant::now();
    sweep(&disc(sectors), &mut reader(sectors, |_| None), &iso, &o).unwrap();
    let bound = t0.elapsed().as_millis() as usize / 250 + 2;
    let n = ticks.0.lock().unwrap().len();
    assert!(
        n <= bound,
        "{n} reports for 4000 batches; a 250 ms tick allows {bound}"
    );
}

// The consumer sends the damage ranges only when they changed: a reply without them means
// "as before", so the damage in the film stays on every tick to the end of the sweep. The
// damage is an earlier run's, since a sweep that finds its own cools the drive down for 30 s.
#[test]
fn a_sweep_keeps_the_main_title_s_damage_while_it_is_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("damaged.iso");
    let sectors = 32 * 600;
    let total = sectors as u64 * 2048;
    let bad = 32 * 2048u64;
    let mut d = disc(sectors);
    let mut title = libfreemkv::DiscTitle::empty();
    title.extents = vec![libfreemkv::disc::Extent {
        start_lba: 0,
        sector_count: sectors,
    }];
    d.titles = vec![title];
    std::fs::write(&iso, vec![0u8; total as usize]).unwrap();
    {
        let mut m = mapfile::Mapfile::create(&d.mapfile_for(&iso), total, "t").unwrap();
        m.record(bad, bad, mapfile::SectorStatus::NonTrimmed)
            .unwrap();
        m.flush().unwrap();
    }
    let ticks = Ticks::default();
    let mut o = opts(true, true);
    o.progress = Some(&ticks);
    o.batch_sectors = Some(32);
    // Slow enough for the consumer to answer the request sent every 100 batches.
    let mut r = reader(sectors, |_| {
        std::thread::sleep(std::time::Duration::from_millis(1));
        None
    });
    sweep(&d, &mut r, &iso, &o).unwrap();
    let t = ticks.0.lock().unwrap();
    assert!(t.len() >= 2, "{} ticks", t.len());
    assert_eq!(t.last().unwrap().work_done, total, "swept to the end");
    for (i, p) in t.iter().enumerate() {
        assert_eq!(p.bytes_bad_in_main_title, bad, "tick {i} of {}", t.len());
        assert_eq!(p.located.num_ranges, 1, "tick {i} of {}", t.len());
    }
}

// R5: a staged image passes only when its title sectors were read. A staging sweep
// stopped part-way leaves them NonTried (zeros from `set_len`): refused like out-of-scope
// ones. Damage (read and failed) still passes: blank + warn + count, never fatal.
#[test]
fn a_staged_title_with_unread_sectors_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("staged.iso");
    let mut d = disc(8192);
    let mut title = libfreemkv::DiscTitle::empty();
    title.extents = vec![libfreemkv::disc::Extent {
        start_lba: 4096,
        sector_count: 1024,
    }];
    d.titles = vec![title];
    let total = 8192u64 * 2048;
    let (start, len) = (4096u64 * 2048, 1024u64 * 2048);
    let stage = |status: Option<mapfile::SectorStatus>| {
        let mut m = mapfile::Mapfile::create(&d.mapfile_for(&iso), total, "t").unwrap();
        m.set_scope(vec![(start, len)]);
        m.record(start, len / 2, mapfile::SectorStatus::Finished)
            .unwrap();
        if let Some(st) = status {
            m.record(start + len / 2, len / 2, st).unwrap();
        }
        m.flush().unwrap();
    };
    stage(None);
    assert!(
        matches!(
            ensure_titles_staged(&iso, &d, &[0]),
            Err(Error::ImageScoped { .. })
        ),
        "half the title was never read: muxing it would emit zeros"
    );
    stage(Some(mapfile::SectorStatus::NonTrimmed));
    ensure_titles_staged(&iso, &d, &[0]).expect("read-but-damaged sectors are not unread");
    stage(Some(mapfile::SectorStatus::Finished));
    ensure_titles_staged(&iso, &d, &[0]).expect("a fully staged title passes");
}

// What a scoped sweep leaves in the map's scope, from a map in the given state.
fn scope_after(
    prepare: impl FnOnce(&mut mapfile::Mapfile, u64),
    resume: bool,
) -> Option<Vec<(u64, u64)>> {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("s.iso");
    let sectors = 8192u32;
    let total = sectors as u64 * 2048;
    let d = disc(sectors);
    std::fs::write(&iso, vec![0xAAu8; total as usize]).unwrap();
    {
        let mut m = mapfile::Mapfile::create(&d.mapfile_for(&iso), total, "t").unwrap();
        prepare(&mut m, total);
        m.flush().unwrap();
    }
    sweep_scoped(
        &d,
        &mut reader(sectors, |_| None),
        &iso,
        &opts(resume, true),
        &[(6000, 100)],
    )
    .unwrap();
    let m = mapfile::Mapfile::load(&d.mapfile_for(&iso)).unwrap();
    m.scope().map(<[_]>::to_vec)
}

#[test]
fn a_scoped_resume_of_a_whole_disc_map_with_progress_leaves_it_whole() {
    let scope = scope_after(
        |m, total| {
            m.record(0, total / 2, mapfile::SectorStatus::Finished)
                .unwrap()
        },
        true,
    );
    assert_eq!(scope, None);
}

#[test]
fn a_scoped_sweep_of_an_untouched_map_stages_its_scope() {
    let scope = scope_after(|_, _| {}, true).expect("the scope is recorded");
    assert_eq!(scope, [(6000 * 2048, 100 * 2048)]);
}

#[test]
fn a_scoped_resume_of_a_staged_map_adds_its_scope_to_the_earlier_one() {
    let scope = scope_after(
        |m, total| {
            m.set_scope(vec![(0, 100 * 2048)]);
            m.record(0, 100 * 2048, mapfile::SectorStatus::Finished)
                .unwrap();
            assert!(total > 0);
        },
        true,
    )
    .expect("still staged");
    assert_eq!(scope, [(0, 100 * 2048), (6000 * 2048, 100 * 2048)]);
}

// A reader whose every read from `bad` on runs `on_fail`, then fails as unreadable media and
// raises the returned stop flag, so the pass ends there without its damage cooldown.
fn stops_on_damage(
    sectors: u32,
    bad: u32,
    mut on_fail: impl FnMut() + Send + 'static,
) -> (Reader, std::sync::Arc<std::sync::atomic::AtomicBool>) {
    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let raised = flag.clone();
    let r = reader(sectors, move |lba| {
        (lba >= bad).then(|| {
            on_fail();
            raised.store(true, std::sync::atomic::Ordering::SeqCst);
            Error::DiscRead {
                sector: lba as u64,
                status: None,
                sense: None,
            }
        })
    });
    (r, flag)
}

// Sweeps a 64-sector disc whose reads fail from sector 32 on, and returns the image's bytes
// from there after checking that the failed batch was recorded as damage.
fn image_past_the_damage(
    iso: &std::path::Path,
    resume: bool,
    on_fail: impl FnMut() + Send + 'static,
) -> Vec<u8> {
    let d = disc(64);
    let (mut r, flag) = stops_on_damage(64, 32, on_fail);
    let mut o = opts(resume, true);
    o.batch_sectors = Some(32);
    o.halt = Some(flag);
    let res = sweep(&d, &mut r, iso, &o).expect("a stop is not an error");
    assert!(res.halted);
    let map = mapfile::Mapfile::load(&d.mapfile_for(iso)).unwrap();
    assert_eq!(
        map.ranges_with(&mapfile::damage_sector_statuses()),
        vec![(32 * 2048, 32 * 2048)]
    );
    std::fs::read(iso).unwrap().split_off(32 * 2048)
}

// A crash can leave bytes in the image that the older map on disk still calls NonTried. A
// resumed pass that cannot read there must zero them, as an uninterrupted rip would have.
#[test]
fn a_resumed_sweep_zeroes_stale_bytes_where_a_read_fails() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("resume-fill.iso");
    let total = 64 * 2048u64;
    std::fs::write(&iso, vec![0x77u8; total as usize]).unwrap();
    let mut map = mapfile::Mapfile::create(&disc(64).mapfile_for(&iso), total, "t").unwrap();
    map.record(0, 32 * 2048, mapfile::SectorStatus::Finished)
        .unwrap();
    map.flush().unwrap();
    drop(map);
    let past = image_past_the_damage(&iso, true, || {});
    assert!(past.iter().all(|&b| b == 0), "stale bytes were kept");
    let kept = std::fs::read(&iso).unwrap();
    assert!(
        kept[..32 * 2048].iter().all(|&b| b == 0x77),
        "the sweep resumed"
    );
}

// An abandoned writer of an earlier run can still write into the image a fresh sweep has just
// emptied: with one alive, a fill must write its zeros instead of trusting the empty image.
#[test]
fn a_fresh_sweep_zeroes_damage_an_abandoned_writer_wrote_over() {
    use std::io::{Seek, SeekFrom, Write};
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("late-write.iso");
    let writer =
        mapfile::Mapfile::create(&disc(64).mapfile_for(&iso), 64 * 2048, "earlier run").unwrap();
    writer.disown_handle().disown();
    let image = iso.clone();
    let past = image_past_the_damage(&iso, false, move || {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .open(&image)
            .unwrap();
        f.seek(SeekFrom::Start(32 * 2048)).unwrap();
        f.write_all(&[0x77u8; 32 * 2048]).unwrap();
    });
    drop(writer);
    assert!(past.iter().all(|&b| b == 0), "the old disc's bytes stayed");
}

// Runs `then` inside the first log event emitted once the image is `len` bytes long: the
// writeback setup logs one on Linux, right after a fresh sweep sized the image it emptied.
struct OnceSized<F> {
    image: std::path::PathBuf,
    len: u64,
    then: std::sync::Mutex<Option<F>>,
}

impl<S, F> tracing_subscriber::Layer<S> for OnceSized<F>
where
    S: tracing::Subscriber,
    F: FnOnce() + Send + 'static,
{
    fn on_event(&self, _: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if std::fs::metadata(&self.image).is_ok_and(|m| m.len() == self.len) {
            let then = self.then.lock().unwrap().take();
            if let Some(then) = then {
                then();
            }
        }
    }
}

// The mount comes back as the fresh sweep empties the image: the abandoned writer's last
// write lands in it and the writer is gone, all before the sweep starts reading. The image is
// still not one that reads zero.
#[test]
fn a_fresh_sweep_does_not_trust_an_image_a_writer_left_after_it_was_emptied() {
    use std::io::{Seek, SeekFrom, Write};
    use tracing_subscriber::layer::SubscriberExt as _;
    // A second live dispatcher, or a parallel test's cached "no interest" drops the event.
    let _second = tracing::Dispatch::new(tracing_subscriber::registry());
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("writer-left.iso");
    let total = 64 * 2048u64;
    let map = disc(64).mapfile_for(&iso);
    let writer = mapfile::Mapfile::create(&map, total, "earlier run").unwrap();
    writer.disown_handle().disown();
    let image = iso.clone();
    let left = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let gone = left.clone();
    let layer = OnceSized {
        image: iso.clone(),
        len: total,
        then: std::sync::Mutex::new(Some(move || {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .open(&image)
                .unwrap();
            f.seek(SeekFrom::Start(32 * 2048)).unwrap();
            f.write_all(&[0x77u8; 32 * 2048]).unwrap();
            drop(writer);
            gone.store(true, std::sync::atomic::Ordering::SeqCst);
        })),
    };
    let subscriber = tracing_subscriber::registry().with(layer);
    let past =
        tracing::subscriber::with_default(subscriber, || image_past_the_damage(&iso, false, || {}));
    assert!(left.load(std::sync::atomic::Ordering::SeqCst));
    assert!(past.iter().all(|&b| b == 0), "the old disc's bytes stayed");
}

// The stall limit sees progress only between items, so one jump's zero-fill goes in pieces.
#[test]
fn a_long_gap_fill_is_sent_in_bounded_items() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("fill.iso");
    let sectors = 64 + 70_000u32;
    let d = disc(sectors);
    let (mut r, flag) = stops_on_damage(sectors, 0, || {});
    let mut o = opts(false, true);
    o.batch_sectors = Some(64);
    o.halt = Some(flag);
    LONGEST_FILL.with(|m| m.set(0));
    sweep(&d, &mut r, &iso, &o).expect("a stop is not an error");
    let longest = LONGEST_FILL.with(|m| m.get());
    assert!(0 < longest && longest <= 64 << 20, "{longest}");
    let map = mapfile::Mapfile::load(&d.mapfile_for(&iso)).unwrap();
    assert_eq!(
        map.ranges_with(&[mapfile::SectorStatus::NonTrimmed]),
        vec![(0, (64 + 65_536) * 2048)]
    );
}

// Runs `then` once, at the first log event of the UDF (names) target.
struct OnNamesLog<F>(std::sync::Mutex<Option<F>>);

impl<S, F> tracing_subscriber::Layer<S> for OnNamesLog<F>
where
    S: tracing::Subscriber,
    F: FnOnce() + Send + 'static,
{
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if event.metadata().target() == "freemkv::udf" {
            let then = self.0.lock().unwrap().take();
            if let Some(then) = then {
                then();
            }
        }
    }
}

// An abandoned writer can rename its old map back after a fresh sweep replaced it.
#[test]
fn a_fresh_sweep_ignores_a_map_put_back_after_it_replaced_the_old_one() {
    use tracing_subscriber::layer::SubscriberExt as _;
    let _second = tracing::Dispatch::new(tracing_subscriber::registry());
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("put-back.iso");
    let total = 64 * 2048u64;
    let d = disc(64);
    let stale = dir.path().join("stale.map");
    let mut m = mapfile::Mapfile::create(&stale, total, "t").unwrap();
    m.record(0, total, mapfile::SectorStatus::Finished).unwrap();
    m.flush().unwrap();
    drop(m);
    let mut old = mapfile::Mapfile::create(&d.mapfile_for(&iso), total, "t").unwrap();
    old.record(0, total, mapfile::SectorStatus::Finished)
        .unwrap();
    old.flush().unwrap();
    drop(old);
    // A non-empty directory cannot be removed: the warning fires once the old map is replaced.
    let undo = dir.path().join("put-back.iso.names-undo");
    std::fs::create_dir(&undo).unwrap();
    std::fs::write(undo.join("keep"), b"x").unwrap();
    let map = d.mapfile_for(&iso);
    let ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = ran.clone();
    let layer = OnNamesLog(std::sync::Mutex::new(Some(move || {
        std::fs::rename(&stale, &map).unwrap();
        seen.store(true, std::sync::atomic::Ordering::SeqCst);
    })));
    let subscriber = tracing_subscriber::registry().with(layer);
    tracing::subscriber::with_default(subscriber, || {
        sweep(&d, &mut reader(64, |_| None), &iso, &opts(false, true)).unwrap();
    });
    assert!(ran.load(std::sync::atomic::Ordering::SeqCst));
    let img = std::fs::read(&iso).unwrap();
    assert!(img.iter().all(|&b| b == 0xAA), "nothing was read");
}

#[test]
fn another_disc_s_map_without_an_image_warns_once_and_starts_fresh() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("other.iso");
    let total = 64 * 2048u64;
    let mut d = disc(64);
    let mut aacs = libfreemkv::test_util::aacs_state().version(2).build();
    aacs.disc_hash = "b".repeat(40);
    d.aacs = Some(aacs);
    let other_map = || {
        let mut m = mapfile::Mapfile::create(&d.mapfile_for(&iso), total, "t").unwrap();
        m.set_disc_hash(&"a".repeat(40));
        m.flush().unwrap();
    };
    let o = CopyOptions {
        decrypt: false,
        multipass: true,
        ..Default::default()
    };

    other_map();
    let text = logged(|| {
        copy(&d, &mut reader(64, |_| None), &iso, &o).unwrap();
    });
    assert_eq!(text.matches("identity does not match").count(), 1, "{text}");
    assert!(!text.contains("refusing"), "{text}");

    other_map();
    std::fs::write(&iso, vec![0u8; total as usize]).unwrap();
    let text = logged(|| {
        assert!(copy(&d, &mut reader(64, |_| None), &iso, &o).is_err());
    });
    assert_eq!(text.matches("identity does not match").count(), 1, "{text}");
}

#[cfg(unix)]
#[test]
fn a_late_write_from_an_abandoned_writer_misses_the_new_image() {
    use std::io::Write as _;
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("held.iso");
    let d = disc(64);
    std::fs::write(&iso, vec![0u8; 64 * 2048]).unwrap();
    let mut old = std::fs::OpenOptions::new().write(true).open(&iso).unwrap();
    let writer = mapfile::Mapfile::create(&d.mapfile_for(&iso), 64 * 2048, "earlier run").unwrap();
    writer.disown_handle().disown();
    sweep(&d, &mut reader(64, |_| None), &iso, &opts(false, true)).unwrap();
    old.write_all(&[0x77u8; 64 * 2048]).unwrap();
    drop(writer);
    let img = std::fs::read(&iso).unwrap();
    assert!(img.iter().all(|&b| b == 0xAA), "the late write landed");
}

// Bytes past the disc's size are another image's: a resume cuts them, with a map or without.
#[test]
fn a_resumed_sweep_cuts_an_image_longer_than_the_disc() {
    for mapped in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let iso = dir.path().join("long.iso");
        let d = disc(64);
        std::fs::write(&iso, vec![0x77u8; 100 * 2048]).unwrap();
        if mapped {
            let mut m = mapfile::Mapfile::create(&d.mapfile_for(&iso), 64 * 2048, "t").unwrap();
            m.record(0, 32 * 2048, mapfile::SectorStatus::Finished)
                .unwrap();
            m.flush().unwrap();
        }
        sweep(&d, &mut reader(64, |_| None), &iso, &opts(true, true)).unwrap();
        let len = std::fs::metadata(&iso).unwrap().len();
        assert_eq!(len, 64 * 2048, "mapped={mapped}");
    }
}

// With no map there is nothing to resume: the image's old content must not survive.
#[test]
fn a_resume_with_no_mapfile_does_not_keep_the_old_image() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("no-map.iso");
    let d = disc(64);
    std::fs::write(&iso, vec![0x77u8; 64 * 2048]).unwrap();
    let mut r = reader(64, |lba| (lba >= 32).then_some(Error::Halted));
    let mut o = opts(true, true);
    o.batch_sectors = Some(32);
    let res = sweep(&d, &mut r, &iso, &o).expect("a stop is not an error");
    assert!(res.halted);
    let img = std::fs::read(&iso).unwrap();
    assert_eq!(img.len(), 64 * 2048);
    assert!(
        img[32 * 2048..].iter().all(|&b| b == 0),
        "old bytes survived"
    );
}

// A stat that fails says nothing about the map: neither it nor the image may be replaced.
#[cfg(unix)]
#[test]
fn a_copy_whose_mapfile_cannot_be_examined_fails_and_keeps_the_image() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("loop.iso");
    let d = disc(64);
    let mf = d.mapfile_for(&iso);
    std::fs::write(&iso, vec![0x5Au8; 64 * 2048]).unwrap();
    // A link to itself: stat answers ELOOP, even to root.
    std::os::unix::fs::symlink(&mf, &mf).unwrap();

    let o = CopyOptions::default();
    let r = copy(&d, &mut reader(64, |_| None), &iso, &o);
    assert!(r.is_err(), "{r:?}");
    let r = sweep(&d, &mut reader(64, |_| None), &iso, &opts(true, true));
    assert!(r.is_err(), "{r:?}");
    assert!(std::fs::read(&iso).unwrap() == vec![0x5Au8; 64 * 2048]);
    assert!(
        std::fs::symlink_metadata(&mf).is_ok(),
        "the map was removed"
    );
}

// A stopped whole-disc sweep leaves unread sectors exactly as a stopped staging does.
#[test]
fn a_whole_disc_map_with_unread_title_sectors_is_refused_too() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("whole.iso");
    let mut d = disc(8192);
    let mut title = libfreemkv::DiscTitle::empty();
    title.extents = vec![libfreemkv::disc::Extent {
        start_lba: 4096,
        sector_count: 1024,
    }];
    d.titles = vec![title];
    let total = 8192u64 * 2048;
    let (start, len) = (4096u64 * 2048, 1024u64 * 2048);
    let stage = |status: Option<mapfile::SectorStatus>| {
        let mut m = mapfile::Mapfile::create(&d.mapfile_for(&iso), total, "t").unwrap();
        m.record(start, len / 2, mapfile::SectorStatus::Finished)
            .unwrap();
        if let Some(st) = status {
            m.record(start + len / 2, len / 2, st).unwrap();
        }
        m.flush().unwrap();
    };
    stage(None);
    assert!(matches!(
        ensure_titles_staged(&iso, &d, &[0]),
        Err(Error::ImageScoped { .. })
    ));
    stage(Some(mapfile::SectorStatus::NonTrimmed));
    ensure_titles_staged(&iso, &d, &[0]).expect("read-but-damaged sectors are not unread");
    stage(Some(mapfile::SectorStatus::Finished));
    ensure_titles_staged(&iso, &d, &[0]).expect("a fully read title passes");

    let mut m = mapfile::Mapfile::create(&d.mapfile_for(&iso), total, "t").unwrap();
    m.record(0, total, mapfile::SectorStatus::Finished).unwrap();
    m.flush().unwrap();
    drop(m);
    ensure_titles_staged(&iso, &d, &[7]).expect("a whole image with nothing unread");
}

#[test]
fn a_sweep_that_ends_in_damage_restores_the_drive_speed() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("speed.iso");
    let d = disc(64);
    let (mut r, flag) = stops_on_damage(64, 32, || {});
    let mut o = opts(false, true);
    o.batch_sectors = Some(32);
    o.halt = Some(flag);
    sweep(&d, &mut r, &iso, &o).expect("a stop is not an error");
    assert!(r.speeds.contains(&0), "{:?}", r.speeds);
    assert_eq!(r.speeds.last(), Some(&0xFFFF), "{:?}", r.speeds);
}

// Before the consumer's first snapshot, this pass's damage must stay in the pending bytes.
#[test]
fn damage_before_the_first_snapshot_stays_pending() {
    let t = 1u64 << 30;
    let bar = SweepBar {
        base: mapfile::MapStats {
            bytes_total: t,
            bytes_pending: t,
            bytes_nontried: t,
            ..Default::default()
        },
        done_before: 0,
        domain: t,
        total_bytes: t,
    };
    let located = libfreemkv::progress::LocatedProgress::default();
    let p = bar.tick(None, None, 0, &located, 64 << 20, 0);
    assert_eq!(p.bytes_pending_total, t);
    let p = bar.tick(None, None, 0, &located, 64 << 20, 16 << 20);
    assert_eq!(
        p.bytes_good_total + p.bytes_pending_total + p.bytes_unreadable_total,
        t
    );
}

// A Stop at the last read leaves batches queued: a slow consumer drops them and the pass is
// reported as stopped.
#[test]
fn a_stop_at_the_last_read_drops_the_queued_batches() {
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("queued.iso");
    let sectors = 40 * 32u32;
    let d = disc(sectors);
    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let raise = flag.clone();
    let mut r = reader(sectors, move |lba| {
        if lba == 39 * 32 {
            raise.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        None
    });
    let mut o = opts(false, true);
    o.batch_sectors = Some(32);
    o.halt = Some(flag);
    sweep::SLOW_CONSUMER.with(|c| c.set(Some((Duration::from_millis(50), Duration::ZERO))));
    let res = sweep(&d, &mut r, &iso, &o);
    sweep::SLOW_CONSUMER.with(|c| c.set(None));
    let res = res.expect("a stop is not an error");
    assert!(res.halted);
    assert!(res.bytes_good < 20 * 32 * 2048, "{}", res.bytes_good);
}

#[test]
fn a_scoped_resume_of_a_whole_disc_map_with_only_damage_leaves_it_whole() {
    let scope = scope_after(
        |m, total| {
            m.record(0, total / 4, mapfile::SectorStatus::NonTrimmed)
                .unwrap()
        },
        true,
    );
    assert_eq!(scope, None);
}

// An ISO 9660 volume descriptor of the disc labelled `label`.
pub(super) fn pvd(label: u8) -> Vec<u8> {
    let mut d = vec![0u8; 2048];
    d[0] = 1;
    d[1..6].copy_from_slice(b"CD001");
    d[6] = 1;
    d[40..72].fill(label);
    d
}

pub(super) type Before = Box<dyn FnMut(u32, u16) -> Option<Error> + Send>;

// The disc labelled `label`, 0x5A outside its descriptor; `before` may fail a read.
pub(super) struct Labelled {
    pub label: u8,
    pub sectors: u32,
    pub before: Before,
}

impl SectorSource for Labelled {
    fn read_sectors(&mut self, lba: u32, count: u16, buf: &mut [u8], _: bool) -> Result<usize> {
        if let Some(e) = (self.before)(lba, count) {
            return Err(e);
        }
        let n = count as usize * 2048;
        for (i, sector) in buf[..n].chunks_mut(2048).enumerate() {
            if lba + i as u32 == 16 {
                sector.copy_from_slice(&pvd(self.label));
            } else {
                sector.fill(0x5A);
            }
        }
        Ok(n)
    }
    fn capacity_sectors(&self) -> u32 {
        self.sectors
    }
}

// A resumed sweep of the disc labelled `label` over disc A's image of `image_sectors` whose
// map has the first `finished` of 8192 sectors read. Returns the result and the image.
fn resume_labelled(
    image_sectors: usize,
    finished: u64,
    label: u8,
    before: Before,
) -> (Result<CopyResult>, Vec<u8>, Vec<u8>) {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("two-discs.iso");
    let d = disc(8192);
    let mut image = vec![0u8; image_sectors * 2048];
    image[16 * 2048..17 * 2048].copy_from_slice(&pvd(b'A'));
    std::fs::write(&iso, &image).unwrap();
    let mut m = mapfile::Mapfile::create(&d.mapfile_for(&iso), d.capacity_bytes, "t").unwrap();
    m.record(0, finished * 2048, mapfile::SectorStatus::Finished)
        .unwrap();
    m.flush().unwrap();
    let mut r = Labelled {
        label,
        sectors: 8192,
        before,
    };
    let res = sweep(&d, &mut r, &iso, &opts(true, true));
    (res, std::fs::read(&iso).unwrap(), image)
}

#[test]
fn a_resumed_sweep_with_another_disc_is_refused() {
    let (res, after, image) = resume_labelled(8192, 100, b'B', Box::new(|_, _| None));
    assert!(
        matches!(
            res,
            Err(Error::MapfileInvalid {
                kind: "disc-mismatch"
            })
        ),
        "{res:?}"
    );
    assert!(after == image, "the other disc's sectors reached the image");
}

#[test]
fn a_resumed_sweep_over_a_cut_image_with_another_disc_is_refused() {
    let (res, after, image) = resume_labelled(100, 8192, b'B', Box::new(|_, _| None));
    assert!(
        matches!(
            res,
            Err(Error::MapfileInvalid {
                kind: "disc-mismatch"
            })
        ),
        "{res:?}"
    );
    assert_eq!(after.len(), image.len(), "the cut image was grown");
}

// With nothing left to read, a drive reset does not fail the same disc's sweep.
#[test]
fn a_unit_attention_does_not_end_a_sweep_with_nothing_to_read() {
    let mut first = true;
    let before: Before = Box::new(move |lba, _| {
        std::mem::take(&mut first).then(|| Error::DiscRead {
            sector: u64::from(lba),
            status: Some(libfreemkv::scsi::SCSI_STATUS_CHECK_CONDITION),
            sense: Some(libfreemkv::scsi::ScsiSense {
                sense_key: 0x06,
                asc: 0x29,
                ascq: 0x00,
            }),
        })
    });
    let (res, _, _) = resume_labelled(8192, 8192, b'A', before);
    res.expect("the same disc");
}

#[test]
fn a_resume_over_an_annotated_map_keeps_the_image() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("annotated.iso");
    let d = disc(8192);
    std::fs::write(&iso, vec![0x5Au8; d.capacity_bytes as usize]).unwrap();
    let text = "0x0 ? 1\n0x0 0x800000 +\t# x\n0x800000 0x800000 ?\n";
    std::fs::write(d.mapfile_for(&iso), text).unwrap();
    sweep(&d, &mut reader(8192, |_| None), &iso, &opts(true, true)).unwrap();
    let image = std::fs::read(&iso).unwrap();
    assert!(
        image[..0x80_0000].iter().all(|&b| b == 0x5A),
        "the part already read was read again"
    );
}

// With no extents to place the damage in, all of it may be the main title's.
#[test]
fn a_sweep_counts_the_damage_against_a_title_without_extents() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("extentless.iso");
    let sectors = 32 * 600;
    let total = sectors as u64 * 2048;
    let bad = 32 * 2048u64;
    let mut d = disc(sectors);
    let mut title = libfreemkv::DiscTitle::empty();
    title.size_bytes = total;
    d.titles = vec![title];
    std::fs::write(&iso, vec![0u8; total as usize]).unwrap();
    {
        let mut m = mapfile::Mapfile::create(&d.mapfile_for(&iso), total, "t").unwrap();
        m.record(bad, bad, mapfile::SectorStatus::NonTrimmed)
            .unwrap();
        m.flush().unwrap();
    }
    let ticks = Ticks::default();
    let mut o = opts(true, true);
    o.progress = Some(&ticks);
    o.batch_sectors = Some(32);
    let mut r = reader(sectors, |_| {
        std::thread::sleep(std::time::Duration::from_millis(1));
        None
    });
    sweep(&d, &mut r, &iso, &o).unwrap();
    let t = ticks.0.lock().unwrap();
    assert!(!t.is_empty());
    for (i, p) in t.iter().enumerate() {
        assert_eq!(p.bytes_bad_in_main_title, bad, "tick {i} of {}", t.len());
    }
}

#[test]
fn a_scoped_sweep_lists_no_damage_outside_its_scope() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("scoped-damage.iso");
    let sectors = 32 * 600;
    let total = sectors as u64 * 2048;
    let mut d = disc(sectors);
    let mut title = libfreemkv::DiscTitle::empty();
    title.extents = vec![libfreemkv::disc::Extent {
        start_lba: 32 * 100,
        sector_count: 32 * 400,
    }];
    d.titles = vec![title];
    std::fs::write(&iso, vec![0u8; total as usize]).unwrap();
    {
        let mut m = mapfile::Mapfile::create(&d.mapfile_for(&iso), total, "t").unwrap();
        m.record(0, 64 * 2048, mapfile::SectorStatus::Finished)
            .unwrap();
        m.record(64 * 2048, 32 * 2048, mapfile::SectorStatus::NonTrimmed)
            .unwrap();
        m.flush().unwrap();
    }
    let ticks = Ticks::default();
    let mut o = opts(true, true);
    o.progress = Some(&ticks);
    o.batch_sectors = Some(32);
    let mut r = reader(sectors, |_| {
        std::thread::sleep(std::time::Duration::from_millis(1));
        None
    });
    sweep_scoped(&d, &mut r, &iso, &o, &[(32 * 100, 32 * 400)]).unwrap();
    let t = ticks.0.lock().unwrap();
    assert!(!t.is_empty());
    for (i, p) in t.iter().enumerate() {
        assert_eq!(p.located.num_ranges, 0, "tick {i} of {}", t.len());
    }
}

// A drive reset met at the start of a sweep still ends it, so the drive is set up again.
#[test]
fn a_unit_attention_at_the_start_of_a_resumed_sweep_ends_it() {
    let mut first = true;
    let before: Before = Box::new(move |lba, _| {
        std::mem::take(&mut first).then(|| Error::DiscRead {
            sector: u64::from(lba),
            status: Some(libfreemkv::scsi::SCSI_STATUS_CHECK_CONDITION),
            sense: Some(libfreemkv::scsi::ScsiSense {
                sense_key: 0x06,
                asc: 0x29,
                ascq: 0x00,
            }),
        })
    });
    let (res, _, _) = resume_labelled(8192, 100, b'A', before);
    let e = res.expect_err("a drive reset");
    assert_eq!(e.code(), libfreemkv::error::E_SCSI_ERROR, "{e:?}");
}

// A mapfile of a 64-sector image, every sector read, and a decrypted-name undo beside it.
fn finished_map_and_undo(mf: &std::path::Path, undo: &std::path::Path) {
    let mut m = mapfile::Mapfile::create(mf, 64 * 2048, "t").unwrap();
    m.record(0, 64 * 2048, mapfile::SectorStatus::Finished)
        .unwrap();
    m.flush().unwrap();
    std::fs::write(undo, b"x").unwrap();
}

// An image that cannot be written keeps its mapfile: a directory in its place here, which
// does not open for writing even for root.
#[cfg(unix)]
#[test]
fn a_fresh_sweep_that_cannot_open_its_image_keeps_the_map() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("dir.iso");
    std::fs::create_dir(&iso).unwrap();
    let d = disc(64);
    let mf = d.mapfile_for(&iso);
    let undo = dir.path().join("dir.iso.names-undo");
    finished_map_and_undo(&mf, &undo);
    let before = std::fs::read(&mf).unwrap();

    let r = sweep(&d, &mut reader(64, |_| None), &iso, &opts(false, true));
    assert!(r.is_err(), "{r:?}");
    assert!(
        std::fs::read(&mf).unwrap() == before,
        "the map was replaced"
    );
    assert!(undo.exists(), "the undo was removed");
}

// A Stop already asked for replaces neither an image nor its mapfile.
#[test]
fn a_stop_before_a_fresh_sweep_keeps_the_old_image() {
    for mapped in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let iso = dir.path().join("old.iso");
        let d = disc(64);
        let mf = d.mapfile_for(&iso);
        let undo = dir.path().join("old.iso.names-undo");
        std::fs::write(&iso, vec![0x5Au8; 64 * 2048]).unwrap();
        if mapped {
            finished_map_and_undo(&mf, &undo);
        }
        let map_before = std::fs::read(&mf).ok();
        // With no map a resume has nothing to resume, and is a fresh sweep too.
        let mut o = opts(!mapped, true);
        o.halt = Some(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
            true,
        )));

        let res = sweep(&d, &mut reader(64, |_| None), &iso, &o).expect("a stop is not an error");
        assert!(res.halted && !res.complete, "mapped={mapped}: {res:?}");
        assert!(
            std::fs::read(&iso).unwrap() == vec![0x5Au8; 64 * 2048],
            "mapped={mapped}: the image was changed"
        );
        assert!(
            std::fs::read(&mf).ok() == map_before,
            "mapped={mapped}: the map was changed"
        );
        assert_eq!(undo.exists(), mapped, "mapped={mapped}: the undo");
    }
}

// A Stop pressed while the read finds the bus dead ends the sweep as a Stop.
#[test]
fn a_stop_during_a_dead_bus_read_ends_the_sweep_halted() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("dead.iso");
    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let raised = flag.clone();
    let mut r = reader(64, move |_| {
        raised.store(true, std::sync::atomic::Ordering::SeqCst);
        Some(Error::ScsiError {
            opcode: libfreemkv::scsi::SCSI_READ_10,
            status: libfreemkv::scsi::SCSI_STATUS_TRANSPORT_FAILURE,
            sense: None,
        })
    });
    let mut o = opts(false, true);
    o.halt = Some(flag);
    let res = sweep(&disc(64), &mut r, &iso, &o);
    assert!(res.as_ref().is_ok_and(|r| r.halted), "{res:?}");
}

// A resumed pass stamps the drive's disc on the map only when it was shown to be the
// image's: not after a Stop, a dead bus or a descriptor that does not read.
#[test]
fn an_unproven_disc_is_not_stamped_on_a_resumed_map() {
    let mut d = disc(8192);
    let mut aacs = libfreemkv::test_util::aacs_state().version(2).build();
    aacs.disc_hash = "b".repeat(40);
    d.aacs = Some(aacs);
    let stamped = |label: u8, stop: bool, before: Before| {
        let dir = tempfile::tempdir().unwrap();
        let iso = dir.path().join("unproven.iso");
        let mut image = vec![0u8; 8192 * 2048];
        image[16 * 2048..17 * 2048].copy_from_slice(&pvd(b'A'));
        std::fs::write(&iso, &image).unwrap();
        let mut m = mapfile::Mapfile::create(&d.mapfile_for(&iso), d.capacity_bytes, "t").unwrap();
        m.record(0, 100 * 2048, mapfile::SectorStatus::Finished)
            .unwrap();
        m.flush().unwrap();
        drop(m);
        let mut r = Labelled {
            label,
            sectors: 8192,
            before,
        };
        let mut o = opts(true, true);
        o.halt = stop.then(|| std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)));
        let res = sweep(&d, &mut r, &iso, &o);
        let map = mapfile::Mapfile::load(&d.mapfile_for(&iso)).unwrap();
        (res, map.disc_hash().map(str::to_string))
    };

    let (res, hash) = stamped(b'B', true, Box::new(|_, _| None));
    assert!(res.as_ref().is_ok_and(|r| r.halted), "{res:?}");
    assert_eq!(hash, None, "after a Stop");

    let dead: Before = Box::new(|_, _| {
        Some(Error::ScsiError {
            opcode: libfreemkv::scsi::SCSI_READ_10,
            status: libfreemkv::scsi::SCSI_STATUS_TRANSPORT_FAILURE,
            sense: None,
        })
    });
    let (res, hash) = stamped(b'B', false, dead);
    assert!(res.is_err(), "{res:?}");
    assert_eq!(hash, None, "over a dead bus");

    let unreadable: Before = Box::new(|lba, count| {
        (lba == 16 && count == 1).then_some(Error::DiscRead {
            sector: 16,
            status: Some(libfreemkv::scsi::SCSI_STATUS_CHECK_CONDITION),
            sense: Some(libfreemkv::scsi::ScsiSense {
                sense_key: 0x03,
                asc: 0x11,
                ascq: 0x00,
            }),
        })
    });
    let (res, hash) = stamped(b'B', false, unreadable);
    res.expect("the pass goes on");
    assert_eq!(hash, None, "with a descriptor that does not read");

    let (res, hash) = stamped(b'A', false, Box::new(|_, _| None));
    res.expect("the same disc");
    assert_eq!(
        hash,
        Some("b".repeat(40)),
        "the disc shown to be the image's"
    );
}

// A Stop with a hung output reports the saved counts: of this pass's scope, not of the
// whole disc or of an earlier staging.
#[test]
fn a_hung_output_reports_the_pending_of_its_own_scope() {
    use std::time::Duration;
    for resume in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let iso = dir.path().join("hung.iso");
        let d = disc(4096);
        if resume {
            std::fs::write(&iso, vec![0u8; d.capacity_bytes as usize]).unwrap();
            let mut m =
                mapfile::Mapfile::create(&d.mapfile_for(&iso), d.capacity_bytes, "t").unwrap();
            m.set_scope(vec![(0, 64 * 2048)]);
            m.record(0, 64 * 2048, mapfile::SectorStatus::Finished)
                .unwrap();
            m.flush().unwrap();
        }
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let raise = flag.clone();
        let mut r = reader(4096, move |lba| {
            if lba == 1056 {
                raise.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            None
        });
        let mut o = opts(resume, true);
        o.batch_sectors = Some(32);
        o.halt = Some(flag);
        sweep::SLOW_CONSUMER.with(|c| c.set(Some((Duration::from_secs(12), Duration::ZERO))));
        let res = sweep_scoped(&d, &mut r, &iso, &o, &[(1024, 64)]);
        sweep::SLOW_CONSUMER.with(|c| c.set(None));
        let res = res.expect("a stop is not an error");
        assert!(res.halted, "resume={resume}");
        assert_eq!(res.bytes_pending, 64 * 2048, "resume={resume}");
    }
}

// The writer is slower than the reads: the queue is full each time the figures are asked for.
#[test]
fn a_slow_writer_still_reports_the_maps_figures() {
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("slow.iso");
    let sectors = 128 * 210;
    let d = disc(sectors);
    let mut o = opts(false, true);
    o.batch_sectors = Some(128);
    sweep::SLOW_CONSUMER.with(|c| c.set(Some((Duration::from_millis(10), Duration::ZERO))));
    let text = logged(|| {
        sweep(&d, &mut reader(sectors, |_| None), &iso, &o).unwrap();
    });
    sweep::SLOW_CONSUMER.with(|c| c.set(None));
    let seen = |l: &str| l.contains("sweep inner iter") && l.contains("bytes_pending=");
    assert!(
        text.lines().any(seen),
        "no figures reached the producer: {text}"
    );
}

// A mapfile that calls more read than the image holds: a title in the missing part is refused.
// Damage past the image's end is no loss.
#[test]
fn a_title_past_the_end_of_a_cut_image_is_refused() {
    let mut d = disc(64);
    d.titles = [0, 40]
        .into_iter()
        .map(|start_lba| {
            let mut t = libfreemkv::DiscTitle::empty();
            t.extents = vec![libfreemkv::disc::Extent {
                start_lba,
                sector_count: 16,
            }];
            t
        })
        .collect();
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("cut.iso");
    std::fs::File::create(&iso)
        .unwrap()
        .set_len(48 * 2048)
        .unwrap();
    let stage = |tail: mapfile::SectorStatus| {
        let mut m = mapfile::Mapfile::create(&d.mapfile_for(&iso), 64 * 2048, "t").unwrap();
        m.record(0, 40 * 2048, mapfile::SectorStatus::Finished)
            .unwrap();
        m.record(40 * 2048, 24 * 2048, tail).unwrap();
        m.flush().unwrap();
    };
    stage(mapfile::SectorStatus::Finished);
    ensure_titles_staged(&iso, &d, &[0]).expect("a title the image holds");
    let r = ensure_titles_staged(&iso, &d, &[1]);
    assert!(
        matches!(
            r,
            Err(Error::ImageTruncated { have, want }) if have == 48 * 2048 && want == 64 * 2048
        ),
        "{r:?}"
    );
    ensure_titles_staged(&iso, &d, &[0, 1]).expect("one of them can still be muxed");
    stage(mapfile::SectorStatus::NonTrimmed);
    ensure_titles_staged(&iso, &d, &[1]).expect("damage past the end is no loss");
}

// A mapfile that is empty or cut short says nothing of the image past it: that part may
// never have been read.
#[test]
fn a_mapfile_that_ends_before_its_image_does_not_make_it_whole() {
    let mut d = disc(64);
    d.titles = [0, 32]
        .into_iter()
        .map(|start_lba| {
            let mut t = libfreemkv::DiscTitle::empty();
            t.extents = vec![libfreemkv::disc::Extent {
                start_lba,
                sector_count: 16,
            }];
            t
        })
        .collect();
    let scoped = |r: Result<()>| matches!(r, Err(Error::ImageScoped { .. }));
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("cut-map.iso");
    // A sparse image of `len` zeros with the mapfile text `map`.
    let pair = |map: &str, len: u64| {
        std::fs::File::create(&iso).unwrap().set_len(len).unwrap();
        std::fs::write(mapfile::mapfile_path_for(&iso), map).unwrap();
    };
    let may_lack = || {
        let map = mapfile::Mapfile::load(&mapfile::mapfile_path_for(&iso)).unwrap();
        may_lack_titles(&map, &iso).unwrap()
    };
    let image = 64 * 2048u64;
    let heading = "# Mapfile. Created by GNU ddrescue version 1.27\n0x0 + 1\n";
    let whole = format!("{heading}0x0 0x20000 +\n");
    let longer = format!("{heading}0x0 0x40000 +\n");

    pair("", image);
    assert!(scoped(ensure_whole_image(&iso)), "empty map");
    assert!(may_lack(), "empty map");
    assert!(scoped(ensure_titles_staged(&iso, &d, &[0])), "empty map");
    assert!(scoped(ensure_titles_staged(&iso, &d, &[1])), "empty map");

    pair("0x0 0x8000 +\n", 0x8000 + (32 << 20) + 2048);
    assert!(scoped(ensure_whole_image(&iso)), "cut map");
    assert!(may_lack(), "cut map");
    ensure_titles_staged(&iso, &d, &[0]).expect("a title the map holds");
    assert!(scoped(ensure_titles_staged(&iso, &d, &[1])), "cut map");

    pair(&whole, image);
    ensure_whole_image(&iso).expect("ddrescue");
    assert!(!may_lack(), "ddrescue");
    ensure_titles_staged(&iso, &d, &[0]).expect("ddrescue");
    ensure_titles_staged(&iso, &d, &[1]).expect("ddrescue");

    // Read further than the image goes: the image was cut.
    pair(&longer, image);
    let cut = ensure_whole_image(&iso);
    assert!(
        matches!(
            cut,
            Err(Error::ImageTruncated {
                have: 0x20000,
                want: 0x40000
            })
        ),
        "{cut:?}"
    );
    assert!(may_lack(), "longer than the image");
    ensure_titles_staged(&iso, &d, &[0]).expect("longer than the image");
    ensure_titles_staged(&iso, &d, &[1]).expect("longer than the image");

    pair("0x0 0x20000 +\n0x20000 0x20000 -\n", image);
    ensure_whole_image(&iso).expect("damage past the image's end");
    pair(&longer, image);
    std::fs::remove_file(&iso).unwrap();
    ensure_whole_image(&iso).expect("a map with no image");

    pair(&whole, image + 512);
    ensure_whole_image(&iso).expect("a tail shorter than a sector");
    pair(&whole, image - 1);
    let cut = ensure_whole_image(&iso);
    assert!(
        matches!(
            cut,
            Err(Error::ImageTruncated {
                have: 0x1FFFF,
                want: 0x20000
            })
        ),
        "{cut:?}"
    );
    pair("0x0 0x20200 +\n", image + 512);
    ensure_whole_image(&iso).expect("an image as long as its map, in 512-byte blocks");
    pair(&whole, image + (1 << 20));
    ensure_whole_image(&iso).expect("zero padding");
    pair(&whole, image + (33 << 20));
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut f = std::fs::OpenOptions::new().write(true).open(&iso).unwrap();
        f.seek(SeekFrom::End(-2048)).unwrap();
        f.write_all(&[0x77u8; 2048]).unwrap();
    }
    ensure_whole_image(&iso).expect("data appended after the disc");
}

// A copy by the disc labelled `label` over disc A's image of a whole disc, whose map has
// every sector read but sector 100, recorded as `bad`. Returns the result and whether the
// image is unchanged.
fn copy_over_disc_a(
    label: u8,
    multipass: bool,
    bad: Option<mapfile::SectorStatus>,
) -> (Result<CopyResult>, bool) {
    let (res, after, image) = copy_over_image(0, label, multipass, bad, Box::new(|_, _| None));
    (res, after == image)
}

// `copy_over_disc_a` with `tail` sectors past the disc's end and `before` on the reader.
// Returns the result, the file afterwards and the image as written.
fn copy_over_image(
    tail: usize,
    label: u8,
    multipass: bool,
    bad: Option<mapfile::SectorStatus>,
    before: Before,
) -> (Result<CopyResult>, Vec<u8>, Vec<u8>) {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("done.iso");
    let d = disc(8192);
    let mut image = vec![0u8; 8192 * 2048];
    image[16 * 2048..17 * 2048].copy_from_slice(&pvd(b'A'));
    image.extend(std::iter::repeat_n(0x77u8, tail * 2048));
    std::fs::write(&iso, &image).unwrap();
    let mut m = mapfile::Mapfile::create(&d.mapfile_for(&iso), d.capacity_bytes, "t").unwrap();
    m.record(0, d.capacity_bytes, mapfile::SectorStatus::Finished)
        .unwrap();
    if let Some(status) = bad {
        m.record(100 * 2048, 2048, status).unwrap();
    }
    m.flush().unwrap();
    drop(m);
    let mut r = Labelled {
        label,
        sectors: 8192,
        before,
    };
    let o = CopyOptions {
        multipass,
        ..Default::default()
    };
    let res = copy(&d, &mut r, &iso, &o);
    (res, std::fs::read(&iso).unwrap(), image)
}

// The finished and the terminal dispatches: (multipass, sector 100's damage).
const LONG_CASES: [(bool, Option<mapfile::SectorStatus>); 4] = [
    (false, None),
    (true, None),
    (true, Some(mapfile::SectorStatus::Unreadable)),
    (false, Some(mapfile::SectorStatus::NonTrimmed)),
];

#[test]
fn a_finished_image_longer_than_the_disc_is_cut_not_read_again() {
    for (multipass, bad) in LONG_CASES {
        let (res, after, image) = copy_over_image(10, b'A', multipass, bad, Box::new(|_, _| None));
        assert!(
            res.as_ref().is_ok_and(|r| r.complete == bad.is_none()),
            "{multipass} {bad:?}: {res:?}"
        );
        assert!(after == image[..8192 * 2048], "{multipass} {bad:?}");
    }
}

#[test]
fn another_disc_leaves_a_long_finished_image_as_it_is() {
    for (multipass, bad) in LONG_CASES {
        let (res, after, image) = copy_over_image(10, b'B', multipass, bad, Box::new(|_, _| None));
        assert_disc_mismatch(&res, after == image);
    }
}

#[test]
fn a_long_finished_image_that_cannot_be_checked_keeps_its_excess() {
    let unreadable: Before = Box::new(|lba, count| {
        (lba == 16 && count == 1).then_some(Error::DiscRead {
            sector: 16,
            status: Some(libfreemkv::scsi::SCSI_STATUS_CHECK_CONDITION),
            sense: Some(libfreemkv::scsi::ScsiSense {
                sense_key: 0x03,
                asc: 0x11,
                ascq: 0x00,
            }),
        })
    });
    let (res, after, image) = copy_over_image(10, b'A', false, None, unreadable);
    assert!(res.as_ref().is_ok_and(|r| r.complete), "{res:?}");
    assert!(after == image, "the excess was not kept");
}

fn assert_disc_mismatch(res: &Result<CopyResult>, unchanged: bool) {
    assert!(
        matches!(
            res,
            Err(Error::MapfileInvalid {
                kind: "disc-mismatch"
            })
        ),
        "{res:?}"
    );
    assert!(unchanged, "the image was changed");
}

#[test]
fn a_finished_image_of_another_disc_is_refused() {
    for multipass in [false, true] {
        let (res, unchanged) = copy_over_disc_a(b'B', multipass, None);
        assert_disc_mismatch(&res, unchanged);
        let (res, _) = copy_over_disc_a(b'A', multipass, None);
        assert!(res.as_ref().is_ok_and(|r| r.complete), "{res:?}");
    }
}

#[test]
fn a_terminal_result_of_another_disc_is_refused() {
    use mapfile::SectorStatus as S;
    for (multipass, status) in [(true, S::Unreadable), (false, S::NonTrimmed)] {
        let (res, unchanged) = copy_over_disc_a(b'B', multipass, Some(status));
        assert_disc_mismatch(&res, unchanged);
        let (res, _) = copy_over_disc_a(b'A', multipass, Some(status));
        assert!(res.as_ref().is_ok_and(|r| !r.complete), "{res:?}");
    }
}

// A staging that adds sectors to an earlier one reads, so a drive reset ends it.
#[test]
fn a_reset_ends_a_staging_that_reads_past_the_earlier_one() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("staged.iso");
    let d = disc(8192);
    let mut image = vec![0u8; 8192 * 2048];
    image[16 * 2048..17 * 2048].copy_from_slice(&pvd(b'A'));
    std::fs::write(&iso, &image).unwrap();
    let mut m = mapfile::Mapfile::create(&d.mapfile_for(&iso), d.capacity_bytes, "t").unwrap();
    m.set_scope(vec![(0, 100 * 2048)]);
    m.record(0, 100 * 2048, mapfile::SectorStatus::Finished)
        .unwrap();
    m.flush().unwrap();
    drop(m);
    let mut first = true;
    let before: Before = Box::new(move |lba, _| {
        std::mem::take(&mut first).then(|| Error::DiscRead {
            sector: u64::from(lba),
            status: Some(libfreemkv::scsi::SCSI_STATUS_CHECK_CONDITION),
            sense: Some(libfreemkv::scsi::ScsiSense {
                sense_key: 0x06,
                asc: 0x29,
                ascq: 0x00,
            }),
        })
    });
    let mut r = Labelled {
        label: b'A',
        sectors: 8192,
        before,
    };
    let res = sweep_scoped(&d, &mut r, &iso, &opts(true, true), &[(6000, 100)]);
    assert!(
        res.as_ref()
            .is_err_and(|e| e.code() == libfreemkv::error::E_SCSI_ERROR),
        "{res:?}"
    );
}

// Cut before its volume descriptors end, an image is too little to keep and nothing tells
// whose it is: it is read again from the disc in the drive.
#[test]
fn an_image_cut_before_its_descriptors_end_is_read_again() {
    let mut want = vec![0x5Au8; 8192 * 2048];
    want[16 * 2048..17 * 2048].copy_from_slice(&pvd(b'B'));
    for image_sectors in [17, 40] {
        let (res, after, _) = resume_labelled(image_sectors, 8192, b'B', Box::new(|_, _| None));
        res.expect("a fresh sweep");
        assert!(
            after == want,
            "{image_sectors}: the old image's sectors stayed"
        );
    }
}

// The set terminator is the same on every disc: matching it proves nothing.
#[test]
fn a_terminator_does_not_prove_the_disc() {
    struct Terminated(Labelled);
    fn terminator() -> Vec<u8> {
        let mut d = vec![0u8; 2048];
        d[0] = 255;
        d[1..6].copy_from_slice(b"CD001");
        d[6] = 1;
        d
    }
    impl SectorSource for Terminated {
        fn read_sectors(
            &mut self,
            lba: u32,
            count: u16,
            buf: &mut [u8],
            recovery: bool,
        ) -> Result<usize> {
            let n = self.0.read_sectors(lba, count, buf, recovery)?;
            for (i, sector) in buf[..n].chunks_mut(2048).enumerate() {
                if lba + i as u32 == 17 {
                    sector.copy_from_slice(&terminator());
                }
            }
            Ok(n)
        }
        fn capacity_sectors(&self) -> u32 {
            self.0.sectors
        }
    }
    let mut d = disc(8192);
    let mut aacs = libfreemkv::test_util::aacs_state().version(2).build();
    aacs.disc_hash = "b".repeat(40);
    d.aacs = Some(aacs);
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("terminator.iso");
    let mut image = vec![0u8; 8192 * 2048];
    image[16 * 2048..17 * 2048].copy_from_slice(&pvd(b'A'));
    image[17 * 2048..18 * 2048].copy_from_slice(&terminator());
    std::fs::write(&iso, &image).unwrap();
    let mut m = mapfile::Mapfile::create(&d.mapfile_for(&iso), d.capacity_bytes, "t").unwrap();
    m.record(0, 100 * 2048, mapfile::SectorStatus::Finished)
        .unwrap();
    m.flush().unwrap();
    drop(m);
    let before: Before = Box::new(|lba, count| {
        (lba == 16 && count == 1).then_some(Error::DiscRead {
            sector: 16,
            status: Some(libfreemkv::scsi::SCSI_STATUS_CHECK_CONDITION),
            sense: Some(libfreemkv::scsi::ScsiSense {
                sense_key: 0x03,
                asc: 0x11,
                ascq: 0x00,
            }),
        })
    });
    let mut r = Terminated(Labelled {
        label: b'B',
        sectors: 8192,
        before,
    });
    sweep(&d, &mut r, &iso, &opts(true, true)).expect("the pass goes on");
    let map = mapfile::Mapfile::load(&d.mapfile_for(&iso)).unwrap();
    assert_eq!(map.disc_hash(), None);
}

#[derive(Default)]
struct Lines(std::sync::Mutex<Vec<String>>);
impl crate::sink::Sink for Lines {
    fn log(&self, _: crate::sink::Level, msg: &str) {
        self.0.lock().unwrap().push(msg.to_string());
    }
}

impl Lines {
    // How often the user was told an other-mode image is overwritten.
    fn overwrites(&self) -> usize {
        let lines = self.0.lock().unwrap();
        let said = lines
            .iter()
            .filter(|m| m.contains("other raw/decrypt mode"));
        said.count()
    }
}

// A volume too full for a new mapfile, with an abandoned writer still on the image: removing
// it frees nothing, so the image and its map both stay, and no overwrite is announced.
#[test]
fn a_full_volume_leaves_no_image_without_its_map() {
    for full in [1, 2] {
        let dir = tempfile::tempdir().unwrap();
        let iso = dir.path().join("full.iso");
        let d = disc(64);
        let mf = d.mapfile_for(&iso);
        std::fs::write(&iso, vec![0x5Au8; 64 * 2048]).unwrap();
        let mut writer = mapfile::Mapfile::create(&mf, 64 * 2048, "earlier run").unwrap();
        writer
            .record(0, 64 * 2048, mapfile::SectorStatus::Finished)
            .unwrap();
        writer.flush().unwrap();
        writer.disown_handle().disown();
        let map_before = std::fs::read(&mf).unwrap();

        let sink = Lines::default();
        let op = libfreemkv::Halt::new();
        let halt = EngineHalt::new(&op, None).with_sink(&sink);
        halt.note_other_mode();
        mapfile::CREATE_FULL.set(full);
        let mut r = reader(64, |_| None);
        let res = sweep_titled(&d, &mut r, &iso, &opts(false, true), None, &halt, None);
        mapfile::CREATE_FULL.set(0);
        assert!(res.is_err(), "{full}: {res:?}");
        assert!(
            std::fs::read(&iso).unwrap() == vec![0x5Au8; 64 * 2048],
            "{full}: the image was changed"
        );
        assert!(
            std::fs::read(&mf).ok() == Some(map_before),
            "{full}: the map was changed"
        );
        assert_eq!(sink.overwrites(), 0, "{full}: said, but the image stays");
        drop(writer);
    }
}

// On a full volume the image is emptied before its new map is made: the user is told then, once.
#[test]
fn a_full_volume_says_an_other_mode_image_is_overwritten() {
    // Full once: the emptied image made room. Full twice: the pass fails, the image is gone.
    for full in [1, 2] {
        let dir = tempfile::tempdir().unwrap();
        let iso = dir.path().join("full.iso");
        let d = disc(64);
        std::fs::write(&iso, vec![0x5Au8; 64 * 2048]).unwrap();
        drop(mapfile::Mapfile::create(&d.mapfile_for(&iso), 64 * 2048, "t").unwrap());
        let sink = Lines::default();
        let op = libfreemkv::Halt::new();
        let halt = EngineHalt::new(&op, None).with_sink(&sink);
        halt.note_other_mode();
        mapfile::CREATE_FULL.set(full);
        let mut r = reader(64, |_| None);
        let res = sweep_titled(&d, &mut r, &iso, &opts(false, true), None, &halt, None);
        mapfile::CREATE_FULL.set(0);
        assert_eq!(res.is_ok(), full == 1, "{full}: {res:?}");
        assert_ne!(
            std::fs::read(&iso).unwrap(),
            vec![0x5Au8; 64 * 2048],
            "{full}"
        );
        assert_eq!(sink.overwrites(), 1, "{full}");
    }
}

// A Stop that gives up on the output reports the undecryptable units of the map it last saved.
#[test]
fn a_stop_on_an_abandoned_output_reports_the_blanked_units_it_saved() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("abandoned.iso");
    let op = libfreemkv::Halt::new();
    let stop = op.clone();
    let mut r = reader(64, move |_| {
        stop.cancel();
        None
    });
    let halt = EngineHalt::new(&op, None);
    FIRST_BLANKED.set(40);
    TEARDOWN_ERROR.set(Some(|| Error::Halted));
    let res = sweep_titled(
        &disc(64),
        &mut r,
        &iso,
        &opts(false, true),
        None,
        &halt,
        None,
    );
    FIRST_BLANKED.set(0);
    TEARDOWN_ERROR.set(None);
    let res = res.expect("a stop is not an error");
    assert!(res.halted && res.bytes_good > 0, "{res:?}");
    assert_eq!(halt.blanked(), 40);
}

// A Stop pressed while a read fails ends the sweep as a Stop, and the block stays unread.
#[test]
fn a_stop_during_a_failed_read_ends_the_sweep_halted() {
    for (skip_on_error, sense_key, asc) in [(false, 0x03u8, 0x11u8), (true, 0x06, 0x28)] {
        let dir = tempfile::tempdir().unwrap();
        let iso = dir.path().join("failed.iso");
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let raised = flag.clone();
        let mut r = reader(64, move |lba| {
            raised.store(true, std::sync::atomic::Ordering::SeqCst);
            Some(Error::DiscRead {
                sector: u64::from(lba),
                status: Some(libfreemkv::scsi::SCSI_STATUS_CHECK_CONDITION),
                sense: Some(libfreemkv::scsi::ScsiSense {
                    sense_key,
                    asc,
                    ascq: 0,
                }),
            })
        });
        let mut o = opts(false, skip_on_error);
        o.halt = Some(flag);
        let res = sweep(&disc(64), &mut r, &iso, &o);
        assert!(res.as_ref().is_ok_and(|r| r.halted), "{res:?}");
        let map = mapfile::Mapfile::load(&disc(64).mapfile_for(&iso)).unwrap();
        assert_eq!(
            map.ranges_with(&[mapfile::SectorStatus::NonTried]),
            vec![(0, 64 * 2048)]
        );
    }
}

// A Stop while a copy with no pass to run checks the disc ends it as a Stop.
#[test]
fn a_stop_ends_a_copy_that_has_nothing_to_read() {
    use mapfile::SectorStatus as S;
    for (multipass, bad) in [
        (false, None),
        (true, Some(S::Unreadable)),
        (false, Some(S::NonTrimmed)),
    ] {
        for early in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let iso = dir.path().join("done.iso");
            let d = disc(8192);
            let mut image = vec![0u8; 8192 * 2048];
            image[16 * 2048..17 * 2048].copy_from_slice(&pvd(b'A'));
            std::fs::write(&iso, &image).unwrap();
            let mut m =
                mapfile::Mapfile::create(&d.mapfile_for(&iso), d.capacity_bytes, "t").unwrap();
            m.record(0, d.capacity_bytes, S::Finished).unwrap();
            if let Some(status) = bad {
                m.record(100 * 2048, 2048, status).unwrap();
            }
            m.flush().unwrap();
            drop(m);
            let op = libfreemkv::Halt::new();
            if early {
                op.cancel();
            }
            let stop = op.clone();
            let mut r = Labelled {
                label: b'A',
                sectors: 8192,
                before: Box::new(move |_, _| {
                    stop.cancel();
                    None
                }),
            };
            let o = CopyOptions {
                multipass,
                ..Default::default()
            };
            let out = copy_with(&op, &d, &mut r, &iso, &o);
            assert!(out.is_stopped(), "multipass={multipass} early={early}");
            assert!(
                out.value().is_some_and(|r| r.halted && !r.complete),
                "multipass={multipass} early={early}: {:?}",
                out.value()
            );
            assert!(std::fs::read(&iso).unwrap() == image, "the image changed");
        }
    }
}

// Nothing is left to read and the disc's descriptor does not read: the pass writes nothing into
// the image, and whose the bytes past the disc's end are was not shown.
#[test]
fn a_sweep_with_nothing_to_read_keeps_the_excess_it_cannot_check() {
    let dead: Before = Box::new(|lba, _| {
        (lba == 16).then_some(Error::DiscRead {
            sector: 16,
            status: Some(libfreemkv::scsi::SCSI_STATUS_CHECK_CONDITION),
            sense: Some(libfreemkv::scsi::ScsiSense {
                sense_key: 0x03,
                asc: 0x11,
                ascq: 0x00,
            }),
        })
    });
    let (res, after, image) = resume_labelled(8202, 8192, b'A', dead);
    res.expect("nothing to read");
    assert!(after == image, "the excess was cut");
}

// A link cannot be swapped for a new file, so the late writer's hazard is at least logged.
#[cfg(unix)]
#[test]
fn a_late_writer_behind_a_linked_image_is_logged() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("held.iso");
    let target = dir.path().join("nas.iso");
    let d = disc(64);
    std::fs::write(&target, vec![0u8; 64 * 2048]).unwrap();
    std::os::unix::fs::symlink(&target, &iso).unwrap();
    let writer = mapfile::Mapfile::create(&d.mapfile_for(&iso), 64 * 2048, "earlier run").unwrap();
    writer.disown_handle().disown();
    let text = logged(|| {
        sweep(&d, &mut reader(64, |_| None), &iso, &opts(false, true)).unwrap();
    });
    drop(writer);
    assert!(
        text.contains("an abandoned writer still holds this image"),
        "{text}"
    );
    let meta = std::fs::symlink_metadata(&iso).unwrap();
    assert!(meta.file_type().is_symlink(), "the link was replaced");
}

// A drive that answers nothing shows neither whose the image is nor that the pass will write it.
#[test]
fn a_sweep_a_dead_drive_ends_keeps_the_excess() {
    for finished in [100, 10] {
        let dead: Before = Box::new(|_, _| {
            Some(Error::ScsiError {
                opcode: libfreemkv::scsi::SCSI_READ_10,
                status: libfreemkv::scsi::SCSI_STATUS_TRANSPORT_FAILURE,
                sense: None,
            })
        });
        let (res, after, image) = resume_labelled(8202, finished, b'A', dead);
        assert!(res.is_err(), "finished={finished}: {res:?}");
        assert!(after == image, "finished={finished}: the excess was cut");
    }
}

// The undo is bound to the image's length: cut, it could never be applied.
#[test]
fn a_long_image_keeps_its_excess_while_an_undo_is_left() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("long.iso");
    std::fs::write(&iso, vec![0x77u8; 100 * 2048]).unwrap();
    let undo = names::names_undo_path(&iso);
    std::fs::write(&undo, b"x").unwrap();
    let cut = || {
        let image = image_state(&iso, 64 * 2048).unwrap();
        cut_if_checked(&iso, &image, true).unwrap();
        std::fs::metadata(&iso).unwrap().len()
    };
    assert_eq!(cut(), 100 * 2048, "cut with an undo left");
    std::fs::remove_file(&undo).unwrap();
    assert_eq!(cut(), 64 * 2048);
}

// The check gets no answer, but the pass then writes into the image: the excess goes.
#[test]
fn a_sweep_that_reads_cuts_the_excess_it_could_not_check() {
    let unreadable: Before = Box::new(|lba, _| {
        (lba == 16).then_some(Error::DiscRead {
            sector: 16,
            status: Some(libfreemkv::scsi::SCSI_STATUS_CHECK_CONDITION),
            sense: Some(libfreemkv::scsi::ScsiSense {
                sense_key: 0x03,
                asc: 0x11,
                ascq: 0x00,
            }),
        })
    });
    let (res, after, _) = resume_labelled(8202, 100, b'A', unreadable);
    assert!(res.is_ok(), "{res:?}");
    assert_eq!(after.len(), 8192 * 2048);
}

fn unreadable(sector: u32, sense_key: u8) -> Error {
    Error::DiscRead {
        sector: u64::from(sector),
        status: Some(libfreemkv::scsi::SCSI_STATUS_CHECK_CONDITION),
        sense: Some(libfreemkv::scsi::ScsiSense {
            sense_key,
            asc: 0x11,
            ascq: 0x00,
        }),
    }
}

// The check gets no answer and a Stop ends the pass after it wrote some of it.
#[test]
fn a_stopped_sweep_keeps_the_excess_it_could_not_check() {
    let before: Before = Box::new(|lba, _| match lba {
        16 => Some(unreadable(16, 0x03)),
        4096.. => Some(Error::Halted),
        _ => None,
    });
    let (res, after, _) = resume_labelled(8202, 100, b'A', before);
    let res = res.expect("a stop is not an error");
    assert!(res.halted && res.bytes_good > 100 * 2048, "{res:?}");
    assert_eq!(after.len(), 8202 * 2048, "the excess was cut");
}

// Neither the check nor the one block left reads: nothing was written into the image. A
// recovered error, as its pause (5 s) is the shortest.
#[test]
fn a_sweep_that_writes_nothing_keeps_the_excess_it_could_not_check() {
    let before: Before =
        Box::new(|lba, _| (lba == 16 || lba >= 8160).then(|| unreadable(lba, 0x01)));
    let (res, after, _) = resume_labelled(8202, 8160, b'A', before);
    let res = res.expect("the pass goes on");
    assert!(!res.halted && res.bytes_pending == 32 * 2048, "{res:?}");
    assert_eq!(after.len(), 8202 * 2048, "the excess was cut");
}
