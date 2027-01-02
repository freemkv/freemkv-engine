use super::*;
use crate::test_api::{EngineOutcome, copy, copy_with, sweep, sweep_scoped, sweep_with};
use crate::test_fixtures::{
    Before, PassTicks, Rip, Runs, all_reads, assert_err, attention_then_lost, audio_title,
    dead_bus, dead_from, filled, fn_reader, image_of_a, labelled, medium_error, plant, pvd,
    sense_error,
};
use libfreemkv::{Disc, Halt};
use mapfile::SectorStatus::{self, Finished, NonTried, NonTrimmed, Unreadable};
use std::io::{Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing_subscriber::layer::SubscriberExt as _;

pub(super) fn disc(sectors: u32) -> Disc {
    Disc {
        volume_id: "SWEEPCONTRACT".into(),
        ..crate::test_fixtures::blank_disc(sectors)
    }
}

/// A disc of `sectors` with a title over each of these `(first, count)` sectors.
fn titled(sectors: u32, extents: &[(u32, u32)]) -> Disc {
    let titles = extents.iter().map(|&e| audio_title(&[e], "eng"));
    Disc {
        titles: titles.collect(),
        ..disc(sectors)
    }
}

/// `disc`, and the AACS disc hash `b…b`.
fn hashed(disc: Disc) -> Disc {
    let mut aacs = libfreemkv::test_util::aacs_state().version(2).build();
    aacs.disc_hash = "b".repeat(40);
    Disc {
        aacs: Some(aacs),
        ..disc
    }
}

/// A disc of 0xAA that always reads.
fn good(sectors: u32) -> impl SectorSource {
    filled(sectors, 0xAA, |_, _| None)
}

/// A disc of 0xAA whose reads from `at` on raise `op` and answer `then`.
fn stops_at(
    op: &Halt,
    sectors: u32,
    at: u32,
    mut then: impl FnMut(u32) -> Option<Error> + Send,
) -> impl SectorSource {
    let op = op.clone();
    filled(sectors, 0xAA, move |lba, _| {
        (lba >= at).then(|| op.cancel())?;
        then(lba)
    })
}

/// Records every `SET CD SPEED`.
struct Speeds<R>(R, Vec<u16>);

impl<R: SectorSource> SectorSource for Speeds<R> {
    fn read_sectors(&mut self, lba: u32, n: u16, buf: &mut [u8], deep: bool) -> Result<usize> {
        self.0.read_sectors(lba, n, buf, deep)
    }
    fn capacity_sectors(&self) -> u32 {
        self.0.capacity_sectors()
    }
    fn set_speed(&mut self, kbs: u16) {
        self.1.push(kbs);
    }
}

#[derive(Clone, Default)]
struct LogBuf(Arc<Mutex<Vec<u8>>>);
impl Write for LogBuf {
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

type When = Box<dyn Fn(&tracing::Event<'_>) -> bool + Send + Sync>;

/// Runs a closure once, inside the first log event that `When` picks.
struct OnLog<F>(When, Mutex<Option<F>>);

impl<S, F> tracing_subscriber::Layer<S> for OnLog<F>
where
    S: tracing::Subscriber,
    F: FnOnce() + Send + 'static,
{
    fn on_event(&self, e: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if !(self.0)(e) {
            return;
        }
        // Taken out first: what runs here may log.
        let then = self.1.lock().unwrap().take();
        if let Some(then) = then {
            then();
        }
    }
}

/// `f`, with `then` run inside the first log event of this thread that `when` picks.
fn on_log<T>(when: When, then: impl FnOnce() + Send + 'static, f: impl FnOnce() -> T) -> T {
    // As in `logged`.
    let _second = tracing::Dispatch::new(tracing_subscriber::registry());
    let ran = Arc::new(AtomicBool::new(false));
    let seen = ran.clone();
    let then = move || {
        then();
        seen.store(true, Ordering::SeqCst);
    };
    let layer = OnLog(when, Mutex::new(Some(then)));
    let subscriber = tracing_subscriber::registry().with(layer);
    let out = tracing::subscriber::with_default(subscriber, f);
    assert!(ran.load(Ordering::SeqCst), "the event was not logged");
    out
}

fn opts(resume: bool, skip_on_error: bool) -> SweepOptions<'static> {
    SweepOptions {
        resume,
        skip_on_error,
        ..Default::default()
    }
}

fn in_batches(resume: bool, batch: u16) -> SweepOptions<'static> {
    SweepOptions {
        batch_sectors: Some(batch),
        ..opts(resume, true)
    }
}

fn resume(rip: &Rip, reader: &mut dyn SectorSource) -> Result<CopyResult> {
    sweep(&rip.disc, reader, &rip.iso, &opts(true, true))
}

fn start_over(rip: &Rip, reader: &mut dyn SectorSource) -> Result<CopyResult> {
    sweep(&rip.disc, reader, &rip.iso, &opts(false, true))
}

fn filling(fill: u8, sectors: usize) -> Vec<u8> {
    vec![fill; sectors * 2048]
}

/// The map of an abandoned writer that is still alive.
fn abandoned_writer(rip: &Rip) -> mapfile::Mapfile {
    let total = rip.disc.capacity_bytes;
    let writer = mapfile::Mapfile::create(&rip.map_path(), total, "earlier run").unwrap();
    writer.disown_handle().disown();
    writer
}

/// Writes 32 sectors of 0x77 into the image at `iso`, from sector 32 on.
fn late_write(iso: &std::path::Path) {
    let file = std::fs::OpenOptions::new().write(true).open(iso);
    let mut file = file.unwrap();
    file.seek(SeekFrom::Start(32 * 2048)).unwrap();
    file.write_all(&[0x77u8; 32 * 2048]).unwrap();
}

// ── What a resume trusts ──

// Only a corrupt mapfile (InvalidData) makes a resume start over. An unreadable one (a directory
// in its place here, EISDIR even for root; EACCES or EIO on a flaky mount) fails the pass.
#[cfg(unix)]
#[test]
fn a_resume_whose_mapfile_cannot_be_read_fails_instead_of_starting_over() {
    let rip = Rip::of(disc(500));
    let image = filling(0x5A, 500);
    std::fs::write(&rip.iso, &image).unwrap();
    std::fs::create_dir(rip.map_path()).unwrap();
    std::fs::write(rip.map_path().join("keep"), b"x").unwrap();
    let r = resume(&rip, &mut good(500));
    assert!(r.is_err(), "{r:?}");
    assert!(rip.map_path().exists(), "the mapfile was deleted");
    assert!(rip.image() == image, "the image was changed");
}

// A stat that fails says nothing about the map: neither it nor the image may be replaced.
#[cfg(unix)]
#[test]
fn a_copy_whose_mapfile_cannot_be_examined_fails_and_keeps_the_image() {
    let rip = Rip::of(disc(64));
    let (image, map) = (filling(0x5A, 64), rip.map_path());
    std::fs::write(&rip.iso, &image).unwrap();
    // A link to itself: stat answers ELOOP, even to root.
    std::os::unix::fs::symlink(&map, &map).unwrap();
    let r = copy(&rip.disc, &mut good(64), &rip.iso, &CopyOptions::default());
    assert!(r.is_err(), "{r:?}");
    let r = resume(&rip, &mut good(64));
    assert!(r.is_err(), "{r:?}");
    assert!(rip.image() == image, "the image was changed");
    let map = std::fs::symlink_metadata(&map);
    assert!(map.is_ok(), "the map was removed");
}

#[test]
fn a_resume_over_an_annotated_map_keeps_the_image() {
    let rip = Rip::of(disc(8192));
    std::fs::write(&rip.iso, filling(0x5A, 8192)).unwrap();
    let text = "0x0 ? 1\n0x0 0x800000 +\t# x\n0x800000 0x800000 ?\n";
    std::fs::write(rip.map_path(), text).unwrap();
    resume(&rip, &mut good(8192)).unwrap();
    let kept = rip.image()[..0x80_0000].iter().all(|&b| b == 0x5A);
    assert!(kept, "the part already read was read again");
}

// Bytes past the disc's size are another image's: a resume cuts them, with a map or without.
#[test]
fn a_resumed_sweep_cuts_an_image_longer_than_the_disc() {
    for mapped in [false, true] {
        let rip = Rip::of(disc(64)).left(&filling(0x77, 100), &[(0..32, Finished)]);
        if !mapped {
            std::fs::remove_file(rip.map_path()).unwrap();
        }
        resume(&rip, &mut good(64)).unwrap();
        assert_eq!(rip.image().len(), 64 * 2048, "mapped={mapped}");
    }
}

// With no map there is nothing to resume: the image's old content must not survive.
#[test]
fn a_resume_with_no_mapfile_does_not_keep_the_old_image() {
    let rip = Rip::of(disc(64));
    std::fs::write(&rip.iso, filling(0x77, 64)).unwrap();
    let mut reader = filled(64, 0xAA, |lba, _| (lba >= 32).then_some(Error::Halted));
    let r = sweep(&rip.disc, &mut reader, &rip.iso, &in_batches(true, 32));
    assert!(r.expect("a stop is not an error").halted);
    let image = rip.image();
    assert_eq!(image.len(), 64 * 2048);
    assert!(image[32 * 2048..] == [0; 32 * 2048], "old bytes survived");
}

// ── A sweep that starts over ──

// An abandoned writer can rename its old map back after a fresh sweep replaced it.
#[test]
fn a_fresh_sweep_ignores_a_map_put_back_after_it_replaced_the_old_one() {
    let all: Runs<'_> = &[(0..64, Finished)];
    let rip = Rip::of(disc(64)).left(&[], all);
    std::fs::remove_file(&rip.iso).unwrap();
    let stale = rip.iso.with_file_name("stale.map");
    std::fs::copy(rip.map_path(), &stale).unwrap();
    // A non-empty directory cannot be removed: the warning fires once the old map is replaced.
    let undo = names::names_undo_path(&rip.iso);
    std::fs::create_dir(&undo).unwrap();
    std::fs::write(undo.join("keep"), b"x").unwrap();
    let map = rip.map_path();
    on_log(
        Box::new(|e| e.metadata().target() == "freemkv::udf"),
        move || std::fs::rename(&stale, &map).unwrap(),
        || start_over(&rip, &mut good(64)).unwrap(),
    );
    assert!(rip.image() == filling(0xAA, 64), "nothing was read");
}

#[test]
fn another_disc_s_map_without_an_image_warns_once_and_starts_fresh() {
    let o = CopyOptions {
        decrypt: false,
        multipass: true,
        ..Default::default()
    };
    for with_image in [false, true] {
        let rip = Rip::of(hashed(disc(64)))
            .left(&filling(0, 64), &[])
            .edit(|m| m.set_disc_hash(&"a".repeat(40)));
        if !with_image {
            std::fs::remove_file(&rip.iso).unwrap();
        }
        let text = logged(|| {
            let r = copy(&rip.disc, &mut good(64), &rip.iso, &o);
            assert_eq!(r.is_err(), with_image, "{r:?}");
        });
        let warned = text.matches("identity does not match").count();
        assert_eq!(warned, 1, "with_image={with_image}: {text}");
        assert!(with_image || !text.contains("refusing"), "{text}");
    }
}

// An image that cannot be written keeps its mapfile: a directory in its place here, which
// does not open for writing even for root.
#[cfg(unix)]
#[test]
fn a_fresh_sweep_that_cannot_open_its_image_keeps_the_map() {
    let rip = Rip::of(disc(64));
    std::fs::create_dir(&rip.iso).unwrap();
    plant(&rip.disc, &rip.iso, (0, 0), None, &[(0..64, Finished)]);
    let map = rip.map_path();
    let undo = names::names_undo_path(&rip.iso);
    std::fs::write(&undo, b"x").unwrap();
    let before = std::fs::read(&map).unwrap();
    let r = start_over(&rip, &mut good(64));
    assert!(r.is_err(), "{r:?}");
    assert!(std::fs::read(&map).unwrap() == before, "the map changed");
    assert!(undo.exists(), "the undo was removed");
}

// A Stop already asked for replaces neither an image nor its mapfile.
#[test]
fn a_stop_before_a_fresh_sweep_keeps_the_old_image() {
    for mapped in [true, false] {
        let image = filling(0x5A, 64);
        let rip = Rip::of(disc(64)).left(&image, &[(0..64, Finished)]);
        let undo = names::names_undo_path(&rip.iso);
        if mapped {
            std::fs::write(&undo, b"x").unwrap();
        } else {
            std::fs::remove_file(rip.map_path()).unwrap();
        }
        let map = || std::fs::read(rip.map_path()).ok();
        let before = map();
        let op = Halt::new();
        op.cancel();
        // With no map a resume has nothing to resume, and is a fresh sweep too.
        let o = opts(!mapped, true);
        let res = sweep_with(&op, &rip.disc, &mut good(64), &rip.iso, &o);
        let res = res.value().expect("a stop is not an error");
        assert!(res.halted && !res.complete, "mapped={mapped}: {res:?}");
        assert!(rip.image() == image, "mapped={mapped}: the image changed");
        assert!(map() == before, "mapped={mapped}: the map changed");
        assert_eq!(undo.exists(), mapped, "mapped={mapped}: the undo");
    }
}

#[cfg(unix)]
#[test]
fn a_late_write_from_an_abandoned_writer_misses_the_new_image() {
    let rip = Rip::of(disc(64));
    std::fs::write(&rip.iso, filling(0, 64)).unwrap();
    let old = std::fs::OpenOptions::new().write(true).open(&rip.iso);
    let writer = abandoned_writer(&rip);
    start_over(&rip, &mut good(64)).unwrap();
    old.unwrap().write_all(&filling(0x77, 64)).unwrap();
    drop(writer);
    assert!(rip.image() == filling(0xAA, 64), "the late write landed");
}

// A link cannot be swapped for a new file, so the late writer's hazard is at least logged.
#[cfg(unix)]
#[test]
fn a_late_writer_behind_a_linked_image_is_logged() {
    let rip = Rip::of(disc(64));
    let target = rip.iso.with_file_name("nas.iso");
    std::fs::write(&target, filling(0, 64)).unwrap();
    std::os::unix::fs::symlink(&target, &rip.iso).unwrap();
    let writer = abandoned_writer(&rip);
    let text = logged(|| {
        start_over(&rip, &mut good(64)).unwrap();
    });
    drop(writer);
    let said = text.contains("an abandoned writer still holds this image");
    assert!(said, "{text}");
    let meta = std::fs::symlink_metadata(&rip.iso).unwrap();
    assert!(meta.file_type().is_symlink(), "the link was replaced");
}

#[derive(Default)]
struct Lines(Mutex<Vec<String>>);
impl crate::sink::Sink for Lines {
    fn log(&self, _: crate::sink::Level, msg: &str) {
        self.0.lock().unwrap().push(msg.to_string());
    }
}

// A fresh sweep over an other-mode image, on a volume too full for the first `full` maps made.
// Returns also how often the user was told that the image is overwritten.
fn sweep_when_full(rip: &Rip, full: u32) -> (Result<CopyResult>, usize) {
    let (sink, op) = (Lines::default(), Halt::new());
    let halt = EngineHalt::new(&op, None).with_sink(&sink);
    halt.note_other_mode();
    mapfile::CREATE_FULL.set(full);
    let (o, mut reader) = (opts(false, true), good(64));
    let res = sweep_titled(&rip.disc, &mut reader, &rip.iso, &o, None, &halt, None);
    mapfile::CREATE_FULL.set(0);
    let lines = sink.0.lock().unwrap();
    let said = lines
        .iter()
        .filter(|m| m.contains("other raw/decrypt mode"));
    (res, said.count())
}

// With an abandoned writer still on the image, removing it frees nothing: the image and its map
// both stay, and no overwrite is announced.
#[test]
fn a_full_volume_leaves_no_image_without_its_map() {
    for full in [1, 2] {
        let image = filling(0x5A, 64);
        let rip = Rip::of(disc(64));
        std::fs::write(&rip.iso, &image).unwrap();
        let total = 64 * 2048;
        let mut writer = mapfile::Mapfile::create(&rip.map_path(), total, "earlier run").unwrap();
        writer.record(0, total, Finished).unwrap();
        writer.flush().unwrap();
        writer.disown_handle().disown();
        let before = std::fs::read(rip.map_path()).unwrap();
        let (res, said) = sweep_when_full(&rip, full);
        assert!(res.is_err(), "{full}: {res:?}");
        assert!(rip.image() == image, "{full}: the image was changed");
        let map = std::fs::read(rip.map_path()).unwrap();
        assert!(map == before, "{full}: the map was changed");
        assert_eq!(said, 0, "{full}: said, but the image stays");
        drop(writer);
    }
}

// The image is emptied before its new map is made: the user is told then, once.
#[test]
fn a_full_volume_says_an_other_mode_image_is_overwritten() {
    // Full once: the emptied image made room. Full twice: the pass fails, the image is gone.
    for full in [1, 2] {
        let image = filling(0x5A, 64);
        let rip = Rip::of(disc(64)).left(&image, &[]);
        let (res, said) = sweep_when_full(&rip, full);
        assert_eq!(res.is_ok(), full == 1, "{full}: {res:?}");
        assert!(rip.image() != image, "{full}");
        assert_eq!(said, 1, "{full}");
    }
}

// ── What a failed read leaves in the image ──

// Sweeps a 64-sector disc whose reads fail from sector 32 on, after `on_fail`, and returns the
// image's bytes from there. The pass is stopped there, so it needs no damage cooldown.
fn image_past_the_damage(rip: &Rip, resume: bool, mut on_fail: impl FnMut() + Send) -> Vec<u8> {
    let op = Halt::new();
    let mut reader = stops_at(&op, 64, 32, |lba| {
        on_fail();
        Some(unread(lba))
    });
    let o = in_batches(resume, 32);
    let res = sweep_with(&op, &rip.disc, &mut reader, &rip.iso, &o);
    assert!(res.value().expect("a stop is not an error").halted);
    let damage = mapfile::damage_sector_statuses();
    assert_eq!(rip.runs(&damage), [(32, 32)]);
    rip.image().split_off(32 * 2048)
}

fn unread(lba: u32) -> Error {
    Error::DiscRead {
        sector: lba.into(),
        status: None,
        sense: None,
    }
}

// A crash can leave bytes in the image that the older map on disk still calls NonTried. A
// resumed pass that cannot read there must zero them, as an uninterrupted rip would have.
#[test]
fn a_resumed_sweep_zeroes_stale_bytes_where_a_read_fails() {
    let rip = Rip::of(disc(64)).left(&filling(0x77, 64), &[(0..32, Finished)]);
    let past = image_past_the_damage(&rip, true, || {});
    assert!(past == filling(0, 32), "stale bytes were kept");
    let resumed = rip.image()[..32 * 2048] == filling(0x77, 32);
    assert!(resumed, "read again");
}

// An abandoned writer of an earlier run can still write into the image a fresh sweep has just
// emptied: with one alive, a fill must write its zeros instead of trusting the empty image.
#[test]
fn a_fresh_sweep_zeroes_damage_an_abandoned_writer_wrote_over() {
    let rip = Rip::of(disc(64));
    let writer = abandoned_writer(&rip);
    let past = image_past_the_damage(&rip, false, || late_write(&rip.iso));
    drop(writer);
    assert!(past == filling(0, 32), "the old disc's bytes stayed");
}

// The mount comes back as the fresh sweep empties the image: the abandoned writer's last
// write lands in it and the writer is gone, all before the sweep starts reading. The image is
// still not one that reads zero. (On Linux the writeback setup logs once the image is sized.)
#[test]
fn a_fresh_sweep_does_not_trust_an_image_a_writer_left_after_it_was_emptied() {
    let rip = Rip::of(disc(64));
    let writer = abandoned_writer(&rip);
    let (sized, written) = (rip.iso.clone(), rip.iso.clone());
    let past = on_log(
        Box::new(move |_| std::fs::metadata(&sized).is_ok_and(|m| m.len() == 64 * 2048)),
        move || {
            late_write(&written);
            drop(writer);
        },
        || image_past_the_damage(&rip, false, || {}),
    );
    assert!(past == filling(0, 32), "the old disc's bytes stayed");
}

// The stall limit sees progress only between items, so one jump's zero-fill goes in pieces.
#[test]
fn a_long_gap_fill_is_sent_in_bounded_items() {
    let (rip, op) = (Rip::of(disc(64 + 70_000)), Halt::new());
    let mut reader = stops_at(&op, 64 + 70_000, 0, |lba| Some(unread(lba)));
    LONGEST_FILL.set(0);
    let res = sweep_with(
        &op,
        &rip.disc,
        &mut reader,
        &rip.iso,
        &in_batches(false, 64),
    );
    res.value().expect("a stop is not an error");
    let longest = LONGEST_FILL.get();
    assert!(0 < longest && longest <= 64 << 20, "{longest}");
    assert_eq!(rip.runs(&[NonTrimmed]), [(0, 64 + 65_536)]);
}

#[test]
fn a_sweep_that_ends_in_damage_restores_the_drive_speed() {
    let (rip, op) = (Rip::of(disc(64)), Halt::new());
    let reader = stops_at(&op, 64, 32, |lba| Some(unread(lba)));
    let mut reader = Speeds(reader, Vec::new());
    let res = sweep_with(
        &op,
        &rip.disc,
        &mut reader,
        &rip.iso,
        &in_batches(false, 32),
    );
    res.value().expect("a stop is not an error");
    let speeds = reader.1;
    assert!(speeds.contains(&0), "{speeds:?}");
    assert_eq!(speeds.last(), Some(&0xFFFF), "{speeds:?}");
}

// ── A Stop ──

// A Stop that lands mid-read comes back from the drive as `Error::Halted`. That
// is a stop, not damage: no zero-fill, no NonTrimmed, no drop to minimum speed, and
// the pass ends halted (not `Err(Halted)`) whether or not it skips errors.
#[test]
fn a_read_the_stop_interrupts_is_a_stop_not_damage() {
    for skip_on_error in [true, false] {
        let (rip, op) = (Rip::of(disc(4096)), Halt::new());
        let reader = stops_at(&op, 4096, 1024, |_| Some(Error::Halted));
        let mut reader = Speeds(reader, Vec::new());
        let mut o = opts(false, skip_on_error);
        o.batch_sectors = Some(32); // 1024 is a batch boundary in both modes
        let out = sweep_with(&op, &rip.disc, &mut reader, &rip.iso, &o);
        let halted = out.value().is_some_and(|r| r.halted);
        assert!(halted, "skip={skip_on_error}: {out:?}");
        assert!(!reader.1.contains(&0), "skip={skip_on_error}: slowed down");
        let damage = rip.runs(&mapfile::damage_sector_statuses());
        assert!(damage.is_empty(), "skip={skip_on_error}: {damage:?}");
        let unread = rip.runs(&[NonTried]);
        assert_eq!(unread, [(1024, 4096 - 1024)], "skip={skip_on_error}");
    }
}

// Pressed while a read fails, and the block stays unread.
#[test]
fn a_stop_during_a_failed_read_ends_the_sweep_halted() {
    type Fails = fn(u32) -> Error;
    let cases: [(&str, bool, Fails); 3] = [
        ("damage", false, medium_error),
        ("a changed disc", true, |lba| sense_error(lba, 0x06, 0x28)),
        ("a dead bus", true, |_| dead_bus()),
    ];
    for (case, skip_on_error, fails) in cases {
        let (rip, op) = (Rip::of(disc(64)), Halt::new());
        let mut reader = stops_at(&op, 64, 0, |lba| Some(fails(lba)));
        let o = opts(false, skip_on_error);
        let res = sweep_with(&op, &rip.disc, &mut reader, &rip.iso, &o);
        assert!(res.value().is_some_and(|r| r.halted), "{case}: {res:?}");
        assert_eq!(rip.runs(&[NonTried]), [(0, 64)], "{case}");
    }
}

/// `f`, with a sweep consumer that takes `delay` for each item.
fn slow_consumer<T>(delay: Duration, f: impl FnOnce() -> T) -> T {
    sweep::SLOW_CONSUMER.set(Some((delay, Duration::ZERO)));
    let out = f();
    sweep::SLOW_CONSUMER.set(None);
    out
}

// A Stop at the last read leaves batches queued: a slow consumer drops them and the pass is
// reported as stopped.
#[test]
fn a_stop_at_the_last_read_drops_the_queued_batches() {
    let (rip, op) = (Rip::of(disc(40 * 32)), Halt::new());
    let mut reader = stops_at(&op, 40 * 32, 39 * 32, |_| None);
    let o = in_batches(false, 32);
    let res = slow_consumer(Duration::from_millis(50), || {
        sweep_with(&op, &rip.disc, &mut reader, &rip.iso, &o)
    });
    let res = res.value().expect("a stop is not an error");
    assert!(res.halted);
    assert!(res.bytes_good < 20 * 32 * 2048, "{}", res.bytes_good);
}

// A Stop with a hung output reports the saved counts: of this pass's scope, not of the
// whole disc or of an earlier staging.
#[test]
fn a_hung_output_reports_the_pending_of_its_own_scope() {
    for resume in [false, true] {
        let mut rip = Rip::of(disc(4096));
        if resume {
            rip = rip
                .left(&filling(0, 4096), &[(0..64, Finished)])
                .edit(|m| m.set_scope(vec![(0, 64 * 2048)]));
        }
        let op = Halt::new();
        let mut reader = stops_at(&op, 4096, 1056, |_| None);
        let scope = Some(sector_scope_to_bytes(&[(1024, 64)]));
        let (o, halt) = (in_batches(resume, 32), EngineHalt::new(&op, None));
        let res = slow_consumer(Duration::from_secs(12), || {
            sweep_titled(&rip.disc, &mut reader, &rip.iso, &o, scope, &halt, None)
        });
        let res = res.expect("a stop is not an error");
        assert!(res.halted, "resume={resume}");
        assert_eq!(res.bytes_pending, 64 * 2048, "resume={resume}");
    }
}

// A Stop that gives up on the output reports the undecryptable units of the map it last saved.
#[test]
fn a_stop_on_an_abandoned_output_reports_the_blanked_units_it_saved() {
    let (rip, op) = (Rip::of(disc(64)), Halt::new());
    let mut reader = stops_at(&op, 64, 0, |_| None);
    let (o, halt) = (opts(false, true), EngineHalt::new(&op, None));
    FIRST_BLANKED.set(40);
    TEARDOWN_ERROR.set(Some(|| Error::Halted));
    let res = sweep_titled(&rip.disc, &mut reader, &rip.iso, &o, None, &halt, None);
    FIRST_BLANKED.set(0);
    TEARDOWN_ERROR.set(None);
    let res = res.expect("a stop is not an error");
    assert!(res.halted && res.bytes_good > 0, "{res:?}");
    assert_eq!(halt.blanked(), 40);
}

// ── What a sweep reports ──

// `work_done / work_total` is the pass's own 0..=100%: a scoped (MKV-staging)
// sweep's bar runs over its scope, not the absolute disc position.
#[test]
fn a_scoped_sweep_s_bar_runs_from_zero_to_its_scope() {
    let (rip, ticks) = (Rip::of(disc(8192)), PassTicks::default());
    let mut o = opts(false, true);
    o.progress = Some(&ticks);
    sweep_scoped(&rip.disc, &mut good(8192), &rip.iso, &o, &[(4096, 2048)]).unwrap();
    let t = ticks.all();
    let scope = 2048 * 2048;
    assert!(t.iter().all(|p| p.work_total == scope), "{t:?}");
    assert!(t[0].work_done <= 64 * 2048, "{}", t[0].work_done);
    assert_eq!(t.last().unwrap().work_done, scope);
}

// A resumed sweep's first ticks (before any consumer snapshot) start from what the
// mapfile already holds, not from zero.
#[test]
fn a_resumed_sweep_s_first_tick_counts_the_prior_progress() {
    let rip = Rip::of(disc(8192)).left(&filling(0xAA, 8192), &[(0..4096, Finished)]);
    let ticks = PassTicks::default();
    let mut o = opts(true, true);
    o.progress = Some(&ticks);
    sweep(&rip.disc, &mut good(8192), &rip.iso, &o).unwrap();
    let (first, half) = (&ticks.all()[0], 4096 * 2048);
    assert!(first.bytes_good_total >= half, "{first:?}");
    assert!(first.bytes_pending_total <= half, "{first:?}");
    assert!(first.work_done >= half, "{first:?}");
}

// The reporter is a UI tick, throttled like patch's; not one call per batch.
#[test]
fn a_sweep_reports_progress_at_a_tick_not_per_batch() {
    let (rip, ticks) = (Rip::of(disc(32 * 4000)), PassTicks::default());
    let mut o = in_batches(false, 32);
    o.progress = Some(&ticks);
    let t0 = std::time::Instant::now();
    sweep(&rip.disc, &mut good(32 * 4000), &rip.iso, &o).unwrap();
    let bound = t0.elapsed().as_millis() as usize / 250 + 2;
    let n = ticks.all().len();
    assert!(n <= bound, "{n} reports for 4000 batches, {bound} allowed");
}

// The consumer sends the damage ranges only when they changed: a reply without them means "as
// before", so the damage stays on every tick. It is an earlier run's here, since a sweep that
// finds its own cools the drive down for 30 s.
#[test]
fn a_sweep_reports_the_damage_in_its_title_and_scope_on_every_tick() {
    const SECTORS: u32 = 32 * 600;
    let extentless = || {
        let mut title = libfreemkv::DiscTitle::empty();
        title.size_bytes = u64::from(SECTORS) * 2048;
        Disc {
            titles: vec![title],
            ..disc(SECTORS)
        }
    };
    let scope = (32 * 100, 32 * 400);
    type Case<'a> = (
        &'a str,
        Disc,
        Runs<'a>,
        Option<(u32, u32)>,
        (u64, Option<u32>),
    );
    let cases: [Case<'_>; 3] = [
        (
            "in the title",
            titled(SECTORS, &[(0, SECTORS)]),
            &[(32..64, NonTrimmed)],
            None,
            (32 * 2048, Some(1)),
        ),
        // With no extents to place it in, all of it may be the main title's.
        (
            "in a title without extents",
            extentless(),
            &[(32..64, NonTrimmed)],
            None,
            (32 * 2048, None),
        ),
        (
            "outside the title and the scope",
            titled(SECTORS, &[scope]),
            &[(0..64, Finished), (64..96, NonTrimmed)],
            Some(scope),
            (0, Some(0)),
        ),
    ];
    for (case, disc, runs, scope, (in_title, ranges)) in cases {
        let rip = Rip::of(disc).left(&filling(0, SECTORS as usize), runs);
        let ticks = PassTicks::default();
        let mut o = in_batches(true, 32);
        o.progress = Some(&ticks);
        // Slow enough for the consumer to answer the request sent every 100 batches.
        let mut reader = filled(SECTORS, 0xAA, |_, _| {
            std::thread::sleep(Duration::from_millis(1));
            None
        });
        match scope {
            Some(s) => sweep_scoped(&rip.disc, &mut reader, &rip.iso, &o, &[s]),
            None => sweep(&rip.disc, &mut reader, &rip.iso, &o),
        }
        .unwrap();
        let t = ticks.all();
        assert!(t.len() >= 2, "{case}: {} ticks", t.len());
        let last = t.last().unwrap();
        assert_eq!(last.work_done, last.work_total, "{case}");
        for (i, p) in t.iter().enumerate() {
            let at = format!("{case}: tick {i} of {}", t.len());
            assert_eq!(p.bytes_bad_in_main_title, in_title, "{at}");
            let listed = p.located.num_ranges;
            assert!(ranges.is_none_or(|n| n == listed), "{at}: {listed}");
        }
    }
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
    let sum = p.bytes_good_total + p.bytes_pending_total + p.bytes_unreadable_total;
    assert_eq!(sum, t);
}

// The writer is slower than the reads: the queue is full each time the figures are asked for.
#[test]
fn a_slow_writer_still_reports_the_maps_figures() {
    let rip = Rip::of(disc(128 * 210));
    let text = logged(|| {
        slow_consumer(Duration::from_millis(10), || {
            let o = in_batches(false, 128);
            sweep(&rip.disc, &mut good(128 * 210), &rip.iso, &o).unwrap();
        });
    });
    let seen = |l: &str| l.contains("sweep inner iter") && l.contains("bytes_pending=");
    assert!(text.lines().any(seen), "no figures: {text}");
}

// ── What a staged or cut image holds ──

// Only a map that says nothing of the whole disc yet may take the staging's scope.
#[test]
fn a_scoped_resume_records_its_scope_only_over_a_staged_or_untouched_map() {
    type Scope = Option<Vec<(u64, u64)>>;
    let own = (6000 * 2048, 100 * 2048);
    let earlier = (0, 100 * 2048);
    let cases: [(&str, Runs<'_>, Scope, Scope); 4] = [
        ("with progress", &[(0..4096, Finished)], None, None),
        ("with only damage", &[(0..2048, NonTrimmed)], None, None),
        ("untouched", &[], None, Some(vec![own])),
        (
            "staged",
            &[(0..100, Finished)],
            Some(vec![earlier]),
            Some(vec![earlier, own]),
        ),
    ];
    for (case, runs, staged, want) in cases {
        let mut rip = Rip::of(disc(8192)).left(&filling(0xAA, 8192), runs);
        if let Some(scope) = staged {
            rip = rip.edit(|m| m.set_scope(scope));
        }
        let (o, mut reader) = (opts(true, true), good(8192));
        sweep_scoped(&rip.disc, &mut reader, &rip.iso, &o, &[(6000, 100)]).unwrap();
        assert_eq!(rip.map().scope().map(<[_]>::to_vec), want, "{case}");
    }
}

// A sweep stopped part-way leaves title sectors NonTried (zeros from `set_len`): refused like
// out-of-scope ones. Damage (read and failed) still passes: blank + warn + count, never fatal.
#[test]
fn a_title_with_unread_sectors_is_refused() {
    for staged in [true, false] {
        let holding = |tail: SectorStatus| {
            let runs = [(4096..4608, Finished), (4608..5120, tail)];
            let rip = Rip::of(titled(8192, &[(4096, 1024)])).left(&[], &runs);
            std::fs::remove_file(&rip.iso).unwrap();
            rip.edit(|m| {
                if staged {
                    m.set_scope(vec![(4096 * 2048, 1024 * 2048)]);
                }
            })
        };
        for (tail, refused) in [(NonTried, true), (NonTrimmed, false), (Finished, false)] {
            let rip = holding(tail);
            let r = ensure_titles_staged(&rip.iso, &rip.disc, &[0]);
            let scoped = matches!(r, Err(Error::ImageScoped { .. }));
            assert_eq!(scoped, refused, "staged={staged} {tail:?}: {r:?}");
            assert!(refused || r.is_ok(), "staged={staged} {tail:?}: {r:?}");
        }
    }
    let whole = Rip::of(titled(8192, &[(4096, 1024)])).left(&[], &[(0..8192, Finished)]);
    std::fs::remove_file(&whole.iso).unwrap();
    ensure_titles_staged(&whole.iso, &whole.disc, &[7]).expect("nothing is unread");
}

/// A sparse image at `iso` of `len` zeros.
fn sparse(iso: &std::path::Path, len: u64) {
    std::fs::File::create(iso).unwrap().set_len(len).unwrap();
}

// A mapfile that calls more read than the image holds: a title in the missing part is refused.
// Damage past the image's end is no loss.
#[test]
fn a_title_past_the_end_of_a_cut_image_is_refused() {
    let cut = |tail| {
        let runs = [(0..40, Finished), (40..64, tail)];
        let rip = Rip::of(titled(64, &[(0, 16), (40, 16)])).left(&[], &runs);
        sparse(&rip.iso, 48 * 2048);
        rip
    };
    let rip = cut(Finished);
    let staged = |titles: &[usize]| ensure_titles_staged(&rip.iso, &rip.disc, titles);
    staged(&[0]).expect("a title the image holds");
    assert_err!(
        staged(&[1]),
        Error::ImageTruncated {
            have: 0x18000,
            want: 0x20000
        }
    );
    staged(&[0, 1]).expect("one of them can still be muxed");
    let rip = cut(NonTrimmed);
    ensure_titles_staged(&rip.iso, &rip.disc, &[1]).expect("damage past the end is no loss");
}

// A mapfile that is empty or cut short says nothing of the image past it: that part may
// never have been read.
#[test]
fn a_mapfile_that_ends_before_its_image_does_not_make_it_whole() {
    const IMAGE: u64 = 64 * 2048;
    // As GNU ddrescue writes them.
    const WHOLE: &str = "# Mapfile. Created by GNU ddrescue version 1.27\n0x0 + 1\n0x0 0x20000 +\n";
    const LONGER: &str =
        "# Mapfile. Created by GNU ddrescue version 1.27\n0x0 + 1\n0x0 0x40000 +\n";
    #[derive(Debug, PartialEq)]
    enum Is {
        Whole,
        Scoped,
        /// To this length, from that one.
        Cut(u64, u64),
    }
    let rip = Rip::of(titled(64, &[(0, 16), (32, 16)]));
    let iso = &rip.iso;
    let put = |map: &str, len: u64| {
        sparse(iso, len);
        std::fs::write(mapfile::mapfile_path_for(iso), map).unwrap();
    };
    let is = |r: Result<()>| match r {
        Ok(()) => Is::Whole,
        Err(Error::ImageScoped { .. }) => Is::Scoped,
        Err(Error::ImageTruncated { have, want }) => Is::Cut(have, want),
        Err(e) => panic!("{e:?}"),
    };

    // Whether it may lack titles, and which of the two it holds.
    for (case, map, len, whole, lacks, holds) in [
        ("empty map", "", IMAGE, Is::Scoped, true, [false, false]),
        (
            "cut map",
            "0x0 0x8000 +\n",
            0x8000 + (32 << 20) + 2048,
            Is::Scoped,
            true,
            [true, false],
        ),
        ("ddrescue", WHOLE, IMAGE, Is::Whole, false, [true, true]),
        // Read further than the image goes: the image was cut.
        (
            "longer than the image",
            LONGER,
            IMAGE,
            Is::Cut(0x20000, 0x40000),
            true,
            [true, true],
        ),
    ] {
        put(map, len);
        assert_eq!(is(ensure_whole_image(iso)), whole, "{case}");
        let map = mapfile::Mapfile::load(&mapfile::mapfile_path_for(iso)).unwrap();
        assert_eq!(may_lack_titles(&map, iso).unwrap(), lacks, "{case}");
        for (title, held) in holds.into_iter().enumerate() {
            let want = if held { Is::Whole } else { Is::Scoped };
            let got = is(ensure_titles_staged(iso, &rip.disc, &[title]));
            assert_eq!(got, want, "{case}: title {title}");
        }
    }

    let damage_past_the_end = "0x0 0x20000 +\n0x20000 0x20000 -\n";
    for (case, map, len, whole) in [
        ("damage past the end", damage_past_the_end, IMAGE, Is::Whole),
        (
            "a tail shorter than a sector",
            WHOLE,
            IMAGE + 512,
            Is::Whole,
        ),
        (
            "one byte short",
            WHOLE,
            IMAGE - 1,
            Is::Cut(0x1FFFF, 0x20000),
        ),
        ("512-byte blocks", "0x0 0x20200 +\n", IMAGE + 512, Is::Whole),
        ("zero padding", WHOLE, IMAGE + (1 << 20), Is::Whole),
    ] {
        put(map, len);
        assert_eq!(is(ensure_whole_image(iso)), whole, "{case}");
    }
    put(WHOLE, IMAGE + (33 << 20));
    let mut appended = std::fs::OpenOptions::new().write(true).open(iso).unwrap();
    appended.seek(SeekFrom::End(-2048)).unwrap();
    appended.write_all(&[0x77u8; 2048]).unwrap();
    ensure_whole_image(iso).expect("data appended after the disc");
    put(LONGER, IMAGE);
    std::fs::remove_file(iso).unwrap();
    ensure_whole_image(iso).expect("a map with no image");
}

// ── The disc in the drive ──

/// Disc A's image of `image_sectors`, and a map of its 8192 sectors that holds `runs`.
fn rip_of_a(disc: Disc, image_sectors: usize, runs: Runs<'_>) -> (Rip, Vec<u8>) {
    let image = image_of_a(8192, image_sectors);
    (Rip::of(disc).left(&image, runs), image)
}

#[test]
fn a_resumed_sweep_with_another_disc_is_refused() {
    for (case, image_sectors, read) in [("part read", 8192, 100), ("a cut image", 100, 8192)] {
        let (rip, image) = rip_of_a(disc(8192), image_sectors, &[(0..read, Finished)]);
        let r = resume(&rip, &mut labelled(b'B', 8192, |_, _| None));
        assert_err!(
            r,
            Error::MapfileInvalid {
                kind: "disc-mismatch"
            },
            "{case}"
        );
        assert!(rip.image() == image, "{case}: the image was changed");
    }
}

// Cut before its volume descriptors end, an image is too little to keep and nothing tells
// whose it is: it is read again from the disc in the drive.
#[test]
fn an_image_cut_before_its_descriptors_end_is_read_again() {
    let mut want = filling(0x5A, 8192);
    want[16 * 2048..17 * 2048].copy_from_slice(&pvd(b'B'));
    for image_sectors in [17, 40] {
        let (rip, _) = rip_of_a(disc(8192), image_sectors, &[(0..8192, Finished)]);
        resume(&rip, &mut labelled(b'B', 8192, |_, _| None)).expect("a fresh sweep");
        let read = rip.image() == want;
        assert!(read, "{image_sectors}: the old image's sectors stayed");
    }
}

// A reset ends a pass that reads, so the drive is set up again; with nothing left to read it
// does not fail the same disc's sweep.
#[test]
fn a_drive_reset_ends_only_a_sweep_that_reads() {
    for (case, read, scope, fails) in [
        ("nothing to read", 8192, None, false),
        ("a resume", 100, None, true),
        (
            "a staging past the earlier one",
            100,
            Some((6000, 100)),
            true,
        ),
    ] {
        let (mut rip, _) = rip_of_a(disc(8192), 8192, &[(0..read, Finished)]);
        let mut reader = labelled(b'A', 8192, attention_then_lost(0x29, 0..0));
        let r = match scope {
            None => resume(&rip, &mut reader),
            Some(scope) => {
                rip = rip.edit(|m| m.set_scope(vec![(0, read * 2048)]));
                let o = opts(true, true);
                sweep_scoped(&rip.disc, &mut reader, &rip.iso, &o, &[scope])
            }
        };
        let code = r.as_ref().err().map(|e| e.code());
        let want = fails.then_some(libfreemkv::error::E_SCSI_ERROR);
        assert_eq!(code, want, "{case}: {r:?}");
    }
}

// The bytes past the disc's end go once the disc was shown to be the image's, or once the pass
// writes into the image.
#[test]
fn a_sweep_that_cannot_check_the_disc_cuts_the_excess_only_when_it_writes() {
    type Ends = fn(&Result<CopyResult>) -> bool;
    let stopped: Before = Box::new(|lba, _| match lba {
        16 => Some(medium_error(16)),
        4096.. => Some(Error::Halted),
        _ => None,
    });
    // A recovered error, as its pause (5 s) is the shortest.
    let nothing_reads: Before =
        Box::new(|lba, _| (lba == 16 || lba >= 8160).then(|| sense_error(lba, 0x01, 0x11)));
    let dead = || -> Before { Box::new(|_, _| Some(dead_bus())) };
    let cases: [(&str, u64, Before, Ends, usize); 6] = [
        (
            "nothing to read",
            8192,
            dead_from(16, 1),
            |r| r.is_ok(),
            8202,
        ),
        ("a dead drive", 100, dead(), |r| r.is_err(), 8202),
        // Of these ten sectors none is a descriptor.
        (
            "a dead drive, no descriptor",
            10,
            dead(),
            |r| r.is_err(),
            8202,
        ),
        ("it reads", 100, dead_from(16, 1), |r| r.is_ok(), 8192),
        (
            "stopped after it wrote",
            100,
            stopped,
            |r| matches!(r, Ok(r) if r.halted && r.bytes_good > 100 * 2048),
            8202,
        ),
        (
            "nothing written",
            8160,
            nothing_reads,
            |r| matches!(r, Ok(r) if !r.halted && r.bytes_pending == 32 * 2048),
            8202,
        ),
    ];
    for (case, read, before, ends, sectors) in cases {
        let (rip, image) = rip_of_a(disc(8192), 8202, &[(0..read, Finished)]);
        let r = resume(&rip, &mut labelled(b'A', 8192, before));
        assert!(ends(&r), "{case}: {r:?}");
        let after = rip.image();
        assert_eq!(after.len(), sectors * 2048, "{case}");
        if r.is_err() || read == 8192 {
            assert!(after == image, "{case}: the image was changed");
        }
    }
}

// The undo is bound to the image's length: cut, it could never be applied.
#[test]
fn a_long_image_keeps_its_excess_while_an_undo_is_left() {
    let rip = Rip::of(disc(64));
    std::fs::write(&rip.iso, filling(0x77, 100)).unwrap();
    let undo = names::names_undo_path(&rip.iso);
    std::fs::write(&undo, b"x").unwrap();
    let cut = || {
        let image = image_state(&rip.iso, 64 * 2048).unwrap();
        cut_if_checked(&rip.iso, &image, true).unwrap();
        rip.image().len()
    };
    assert_eq!(cut(), 100 * 2048, "cut with an undo left");
    std::fs::remove_file(&undo).unwrap();
    assert_eq!(cut(), 64 * 2048);
}

// A resumed pass stamps the drive's disc on the map only when it was shown to be the
// image's: not after a Stop, a dead bus or a descriptor that does not read.
#[test]
fn an_unproven_disc_is_not_stamped_on_a_resumed_map() {
    type Ends = fn(&EngineOutcome<CopyResult>) -> bool;
    let done: Ends = |r| matches!(r, EngineOutcome::Done(_));
    let cases: [(&str, u8, bool, Before, Ends, bool); 4] = [
        (
            "a Stop",
            b'B',
            true,
            all_reads(),
            |r| r.value().is_some_and(|r| r.halted),
            false,
        ),
        (
            "a dead bus",
            b'B',
            false,
            Box::new(|_, _| Some(dead_bus())),
            |r| matches!(r, EngineOutcome::Failed(_)),
            false,
        ),
        (
            "a dead descriptor",
            b'B',
            false,
            dead_from(16, 1),
            done,
            false,
        ),
        ("the image's disc", b'A', false, all_reads(), done, true),
    ];
    for (case, label, stop, before, ends, stamped) in cases {
        let (rip, _) = rip_of_a(hashed(disc(8192)), 8192, &[(0..100, Finished)]);
        let op = Halt::new();
        if stop {
            op.cancel();
        }
        let mut reader = labelled(label, 8192, before);
        let o = opts(true, true);
        let res = sweep_with(&op, &rip.disc, &mut reader, &rip.iso, &o);
        assert!(ends(&res), "{case}: {res:?}");
        let hash = rip.map().disc_hash().map(str::to_string);
        assert_eq!(hash, stamped.then(|| "b".repeat(40)), "{case}");
    }
}

// The set terminator is the same on every disc: matching it proves nothing.
#[test]
fn a_terminator_does_not_prove_the_disc() {
    let mut terminator = pvd(0);
    terminator[0] = 255;
    let mut image = image_of_a(8192, 8192);
    image[17 * 2048..18 * 2048].copy_from_slice(&terminator);
    let rip = Rip::of(hashed(disc(8192))).left(&image, &[(0..100, Finished)]);
    let mut other = labelled(b'B', 8192, dead_from(16, 1));
    let mut reader = fn_reader(8192, |lba, count, buf: &mut [u8]| {
        other.read_sectors(lba, count, buf, false)?;
        if (lba..lba + u32::from(count)).contains(&17) {
            let at = (17 - lba) as usize * 2048;
            buf[at..at + 2048].copy_from_slice(&terminator);
        }
        Ok(())
    });
    resume(&rip, &mut reader).expect("the pass goes on");
    assert_eq!(rip.map().disc_hash(), None);
}

// ── A copy with nothing left to read ──

// Each way a copy is over: whether it is multipass, and the damage recorded at sector 100.
const OVER: [(bool, Option<SectorStatus>); 4] = [
    (false, None),
    (true, None),
    (true, Some(Unreadable)),
    (false, Some(NonTrimmed)),
];

/// Disc A's image of `image_sectors` with every sector read but for the damage `bad`.
fn over(image_sectors: usize, bad: Option<SectorStatus>) -> (Rip, Vec<u8>) {
    let mut runs = vec![(0..8192, Finished)];
    runs.extend(bad.map(|status| (100..101, status)));
    rip_of_a(disc(8192), image_sectors, &runs)
}

fn copying(multipass: bool) -> CopyOptions<'static> {
    CopyOptions {
        multipass,
        ..Default::default()
    }
}

#[test]
fn a_copy_that_is_over_keeps_its_own_disc_s_image_and_cuts_the_excess() {
    for (multipass, bad) in OVER {
        for image_sectors in [8192, 8202] {
            let case = format!("{multipass} {bad:?} {image_sectors}");
            let (rip, image) = over(image_sectors, bad);
            let mut reader = labelled(b'A', 8192, |_, _| None);
            let r = copy(&rip.disc, &mut reader, &rip.iso, &copying(multipass));
            let complete = r.as_ref().is_ok_and(|r| r.complete == bad.is_none());
            assert!(complete, "{case}: {r:?}");
            assert!(rip.image() == image[..8192 * 2048], "{case}");
        }
    }
}

#[test]
fn a_copy_that_is_over_refuses_another_disc_and_leaves_the_image() {
    for (multipass, bad) in OVER {
        for image_sectors in [8192, 8202] {
            let case = format!("{multipass} {bad:?} {image_sectors}");
            let (rip, image) = over(image_sectors, bad);
            let mut reader = labelled(b'B', 8192, |_, _| None);
            let r = copy(&rip.disc, &mut reader, &rip.iso, &copying(multipass));
            assert_err!(
                r,
                Error::MapfileInvalid {
                    kind: "disc-mismatch"
                },
                "{case}"
            );
            assert!(rip.image() == image, "{case}: the image was changed");
        }
    }
}

#[test]
fn a_long_finished_image_that_cannot_be_checked_keeps_its_excess() {
    let (rip, image) = over(8202, None);
    let mut reader = labelled(b'A', 8192, dead_from(16, 1));
    let r = copy(&rip.disc, &mut reader, &rip.iso, &copying(false));
    assert!(r.as_ref().is_ok_and(|r| r.complete), "{r:?}");
    assert!(rip.image() == image, "the excess was not kept");
}

// A Stop while a copy with no pass to run checks the disc ends it as a Stop.
#[test]
fn a_stop_ends_a_copy_that_has_nothing_to_read() {
    for (multipass, bad) in OVER {
        for early in [true, false] {
            let case = format!("{multipass} {bad:?} early={early}");
            let ((rip, image), op) = (over(8192, bad), Halt::new());
            if early {
                op.cancel();
            }
            let mut reader = labelled(b'A', 8192, |_, _| {
                op.cancel();
                None
            });
            let out = copy_with(&op, &rip.disc, &mut reader, &rip.iso, &copying(multipass));
            assert!(out.is_stopped(), "{case}");
            let stopped = out.value().is_some_and(|r| r.halted && !r.complete);
            assert!(stopped, "{case}: {out:?}");
            assert!(rip.image() == image, "{case}: the image was changed");
        }
    }
}
