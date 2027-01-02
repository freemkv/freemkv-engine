use super::SectorStatus::{Finished, NonScraped, NonTried, NonTrimmed, Unreadable};
use super::*;

const SEC: u64 = 2048;

/// A map in a directory of its own, for the tests to change and read back.
struct Scratch {
    // Dropped first: a dirty map saves itself.
    map: Mapfile,
    dir: tempfile::TempDir,
}

impl std::ops::Deref for Scratch {
    type Target = Mapfile;
    fn deref(&self) -> &Mapfile {
        &self.map
    }
}

impl std::ops::DerefMut for Scratch {
    fn deref_mut(&mut self) -> &mut Mapfile {
        &mut self.map
    }
}

impl Scratch {
    fn path(&self) -> PathBuf {
        self.dir.path().join("out.mapfile")
    }

    /// The map as saved.
    fn saved(&self) -> Mapfile {
        Mapfile::load(&self.path()).unwrap()
    }

    fn text(&self) -> String {
        std::fs::read_to_string(self.path()).unwrap()
    }
}

/// A new map of `total` bytes, nothing tried.
fn create(total: u64) -> Scratch {
    let dir = tempfile::tempdir().unwrap();
    let map = Mapfile::create(&dir.path().join("out.mapfile"), total, "test").unwrap();
    Scratch { map, dir }
}

/// A map file that holds `text`, loaded.
fn open(text: impl AsRef<[u8]>) -> io::Result<Scratch> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("out.mapfile");
    std::fs::write(&path, text).unwrap();
    Mapfile::load(&path).map(|map| Scratch { map, dir })
}

fn invalid_kind(e: &io::Error) -> Option<&'static str> {
    match e.get_ref()?.downcast_ref::<libfreemkv::error::Error>()? {
        libfreemkv::error::Error::MapfileInvalid { kind } => Some(kind),
        _ => None,
    }
}

/// Why `text` is refused; `None` if it loads.
fn refusal(text: impl AsRef<[u8]>) -> Option<&'static str> {
    let e = open(text).err()?;
    assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
    Some(invalid_kind(&e).unwrap_or_else(|| panic!("{e}")))
}

type Run = (u64, u64, SectorStatus);

fn runs(map: &Mapfile) -> Vec<Run> {
    let entries = map.entries().iter();
    entries.map(|e| (e.pos, e.size, e.status)).collect()
}

fn record_all(map: &mut Mapfile, records: &[Run]) {
    for &(pos, size, status) in records {
        map.record(pos, size, status).unwrap();
    }
}

// Pins this crate's `mapfile_path_for` to libfreemkv's `Disc::mapfile_for` (duplicated by
// necessity — libfreemkv can't depend back on this crate).
#[test]
fn agrees_with_libfreemkv_disc_mapfile_for() {
    let disc = libfreemkv::Disc {
        volume_id: "TEST_VOL".into(),
        meta_title: Some("TEST_VOL".into()),
        ..crate::test_fixtures::blank_disc(1024)
    };
    for p in [
        "/tmp/movie.iso",
        "/staging/Some Disc (2024).iso",
        "relative.iso",
        "/tmp/no_extension",
        "/tmp/dots.in.name.iso",
    ] {
        let path = Path::new(p);
        assert_eq!(mapfile_path_for(path), disc.mapfile_for(path), "{p}");
    }
}

// ── Recording ──

// The entries are the maximal runs of `[0, total_size)`: no gap, and no two neighbours with the
// same status.
fn assert_canonical(mf: &Mapfile) {
    let mut end = 0;
    let mut last = None;
    for (i, e) in mf.entries().iter().enumerate() {
        assert_eq!(e.pos, end, "gap or overlap before entry {i}");
        assert!(e.size > 0, "zero-size entry {i}");
        assert_ne!(last, Some(e.status), "entry {i} was not coalesced");
        (end, last) = (e.pos + e.size, Some(e.status));
    }
    assert_eq!(end, mf.total_size(), "the whole image is covered");
}

#[test]
fn record_keeps_the_map_in_as_few_runs_as_it_can() {
    let cases: [(&str, &[Run], &[Run]); 6] = [
        ("none", &[], &[(0, 1000, NonTried)]),
        (
            "inside a run",
            &[(200, 100, Finished)],
            &[
                (0, 200, NonTried),
                (200, 100, Finished),
                (300, 700, NonTried),
            ],
        ),
        (
            "beside its like",
            &[(100, 100, Finished), (200, 100, Finished)],
            &[
                (0, 100, NonTried),
                (100, 200, Finished),
                (300, 700, NonTried),
            ],
        ),
        (
            "over another status",
            &[(200, 100, Unreadable), (200, 100, Finished)],
            &[
                (0, 200, NonTried),
                (200, 100, Finished),
                (300, 700, NonTried),
            ],
        ),
        ("of no size", &[(500, 0, Finished)], &[(0, 1000, NonTried)]),
        (
            "over the whole map",
            &[(0, 500, Finished), (500, 500, Finished)],
            &[(0, 1000, Finished)],
        ),
    ];
    for (case, records, want) in cases {
        let mut mf = create(1000);
        record_all(&mut mf, records);
        assert_eq!(runs(&mf), want, "{case}");
    }
}

// A record that does not change the run count (a sweep extending its Finished run
// into NonTried) edits `entries` in place instead of rebuilding the whole Vec.
#[test]
fn a_record_that_keeps_the_run_count_edits_in_place() {
    let mut mf = create(20_000 * SEC);
    // Runs `* + ?` per 4-sector group: `*` at 4i, `+` at 4i+1, `?` over 4i+2..4i+4.
    for i in 0..5_000u64 {
        mf.record(i * 4 * SEC, SEC, NonTrimmed).unwrap();
        mf.record((i * 4 + 1) * SEC, SEC, Finished).unwrap();
    }
    let (ptr, len) = (mf.entries().as_ptr(), mf.entries().len());
    for i in 0..5_000u64 {
        // Grows each `+` run by one sector into the `?` run after it.
        mf.record((i * 4 + 2) * SEC, SEC, Finished).unwrap();
        assert_eq!(mf.entries().as_ptr(), ptr, "record() rebuilt the entry Vec");
    }
    assert_eq!(mf.entries().len(), len);
    assert_canonical(&mf);
}

// A full rebuild, sort and global coalesce: the reference `record()`'s splice must agree with.
fn reference_record(
    entries: &[MapEntry],
    pos: u64,
    size: u64,
    status: SectorStatus,
) -> Vec<MapEntry> {
    if size == 0 {
        return entries.to_vec();
    }
    let end = pos + size;
    let mut out = Vec::new();
    for e in entries.iter().cloned() {
        let e_end = e.pos + e.size;
        if e_end <= pos || e.pos >= end {
            out.push(e);
            continue;
        }
        if e.pos < pos {
            out.push(MapEntry {
                pos: e.pos,
                size: pos - e.pos,
                status: e.status,
            });
        }
        if e_end > end {
            out.push(MapEntry {
                pos: end,
                size: e_end - end,
                status: e.status,
            });
        }
    }
    out.push(MapEntry { pos, size, status });
    out.sort_by_key(|e| e.pos);
    let mut merged: Vec<MapEntry> = Vec::new();
    for e in out {
        if let Some(last) = merged.last_mut()
            && last.pos + last.size == e.pos
            && last.status == e.status
        {
            last.size += e.size;
            continue;
        }
        merged.push(e);
    }
    merged
}

struct XorShift(u64);
impl XorShift {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn status(&mut self) -> SectorStatus {
        [NonTried, NonTrimmed, NonScraped, Unreadable, Finished][self.below(5) as usize]
    }
}

// Random records (inside, straddling and past the end, leaving gaps; zero-size too) give exactly
// the reference's entries, and the delta-maintained stats equal a full recount after every step.
#[test]
fn localized_record_matches_the_full_rebuild() {
    let mut rng = XorShift(0x9E37_79B9_7F4A_7C15);
    for round in 0..200 {
        let total = 1 + rng.below(400);
        let mut mf = create(total);
        let mut reference = mf.entries().to_vec();
        for step in 0..60 {
            let pos = rng.below(total + 40);
            let size = match rng.below(6) {
                0 => 0,
                1 => rng.below(total + 40) + 1,
                _ => rng.below(12) + 1,
            };
            let status = rng.status();
            mf.record(pos, size, status).unwrap();
            reference = reference_record(&reference, pos, size, status);
            let at = format!("round {round} step {step}: record({pos}, {size}, {status:?})");
            assert_eq!(mf.entries(), reference.as_slice(), "{at}");
            let stats = Mapfile::compute_stats(&reference, total);
            assert_eq!(mf.stats(), stats, "{at}");
        }
        mf.dirty = false;
    }
}

// `promote()` is the per-range `record()` loop in one pass: same entries, same stats.
#[test]
fn promote_matches_recording_each_range() {
    let from = [NonTrimmed, NonScraped];
    let mut rng = XorShift(0xD1B5_4A32_D192_ED03);
    for round in 0..100 {
        let total = 1 + rng.below(300);
        let mut mf = create(total);
        for _ in 0..40 {
            let pos = rng.below(total);
            let size = (rng.below(10) + 1).min(total - pos);
            mf.record(pos, size, rng.status()).unwrap();
        }
        let to = rng.status();
        let mut looped = create(total);
        looped.entries = mf.entries.clone();
        looped.stats = mf.stats;
        for (pos, size) in looped.ranges_with(&from) {
            looped.record(pos, size, to).unwrap();
        }
        mf.promote(&from, to).unwrap();
        assert_eq!(mf.entries(), looped.entries(), "round {round} to {to:?}");
        assert_eq!(mf.stats(), looped.stats(), "round {round} to {to:?}");
        assert_canonical(&mf);
    }
}

// The bound of `Mapfile.entries`, over three passes of a patched disc.
#[test]
fn fragmentation_peaks_then_collapses_as_damage_is_recovered() {
    let mut mf = create(1000 * SEC);
    let regions = [100u64, 400, 700];
    // The sweep: three regions of 64 sectors fail in the readable bulk.
    mf.record(0, 1000 * SEC, Finished).unwrap();
    for base in regions {
        mf.record(base * SEC, 64 * SEC, NonTrimmed).unwrap();
    }
    assert_eq!(mf.entries().len(), 7);
    // Every other sector comes back, the worst case: the first of each region joins the bulk.
    // Then the rest.
    for (first, runs) in [(0, 1 + 3 * 64), (1, 1)] {
        for base in regions {
            for i in (first..64).step_by(2) {
                mf.record((base + i) * SEC, SEC, Finished).unwrap();
            }
        }
        assert_eq!(mf.entries().len(), runs);
    }
    assert_canonical(&mf);
}

#[test]
fn stats_follow_each_record() {
    // Good, unreadable, pending, retryable and never-tried bytes, and the bad ranges.
    type Figures = (u64, u64, u64, u64, u64, u32);
    let steps: [&[(&[Run], Figures)]; 5] = [
        &[(
            &[(0, 400, Finished), (400, 100, Unreadable)],
            (400, 100, 500, 0, 500, 1),
        )],
        &[
            (
                &[
                    (0, 300, Finished),
                    (300, 200, NonTrimmed),
                    (500, 100, Unreadable),
                    (600, 400, Finished),
                ],
                (700, 100, 200, 200, 0, 1),
            ),
            (&[(300, 100, Finished)], (800, 100, 100, 100, 0, 1)),
        ],
        &[
            (&[(200, 400, NonTrimmed)], (0, 0, 1000, 400, 600, 0)),
            (&[(200, 400, Finished)], (400, 0, 600, 0, 600, 0)),
        ],
        &[(
            &[(100, 50, Unreadable), (300, 50, Unreadable)],
            (0, 100, 900, 0, 900, 2),
        )],
        &[(
            &[
                (0, 250, Finished),
                (250, 250, Unreadable),
                (500, 250, NonTrimmed),
            ],
            (250, 250, 500, 250, 250, 1),
        )],
    ];
    for steps in steps {
        let mut mf = create(1000);
        for (records, want) in steps {
            record_all(&mut mf, records);
            let s = mf.stats();
            let got = (
                s.bytes_good,
                s.bytes_unreadable,
                s.bytes_pending,
                s.bytes_retryable,
                s.bytes_nontried,
                s.num_bad_ranges,
            );
            assert_eq!(got, *want, "after {records:?}");
            assert_eq!(s.bytes_total, 1000);
        }
    }
}

// The retry queue asks for two statuses at once.
#[test]
fn ranges_with_lists_every_run_in_one_of_the_statuses_in_order() {
    let mut mf = create(1000);
    let records = [
        (100, 50, Unreadable),
        (200, 100, NonTrimmed),
        (300, 50, Unreadable),
        (400, 100, NonScraped),
    ];
    record_all(&mut mf, &records);
    assert_eq!(mf.ranges_with(&[Unreadable]), [(100, 50), (300, 50)]);
    let retry = mf.ranges_with(&[NonTrimmed, NonScraped]);
    assert_eq!(retry, [(200, 100), (400, 100)]);
}

#[test]
fn record_rejects_range_overflowing_u64() {
    let mut mf = create(1000);
    let e = mf.record(u64::MAX - 4, 16, Finished).unwrap_err();
    assert_eq!(invalid_kind(&e), Some("range"), "{e}");
}

#[test]
fn is_all_holds_only_for_a_range_wholly_in_one_status() {
    let mut mf = create(0x4000);
    mf.record(0x1000, 0x800, Finished).unwrap();
    for (case, pos, size, status, want) in [
        ("the whole leading run", 0, 0x1000, NonTried, true),
        ("the trailing run", 0x1800, 0x2800, NonTried, true),
        ("inside a run", 0x800, 0x400, NonTried, true),
        ("across the Finished run", 0x800, 0x1000, NonTried, false),
        ("the Finished run", 0x1000, 0x800, Finished, true),
        ("past the map's coverage", 0x3000, 0x2000, NonTried, false),
        ("wholly past it", 0x5000, 0x10, NonTried, false),
        ("an overflowing range", u64::MAX, 2, NonTried, false),
        ("an empty range", 0x1000, 0, NonTried, true),
    ] {
        assert_eq!(mf.is_all(pos, size, status), want, "{case}");
    }
}

#[test]
fn the_damage_epoch_moves_only_when_damage_or_scope_changes() {
    let mut mf = create(0x4000);
    type Step = fn(&mut Mapfile);
    let steps: [(&str, bool, Step); 7] = [
        ("good data over unread bytes", false, |mf| {
            mf.record(0, 0x800, Finished).unwrap();
        }),
        ("new damage", true, |mf| {
            mf.record(0x800, 0x800, NonTrimmed).unwrap();
        }),
        ("the same damage again", false, |mf| {
            mf.record(0x800, 0x800, NonTrimmed).unwrap();
        }),
        ("recovered damage", true, |mf| {
            mf.record(0x800, 0x400, Finished).unwrap();
        }),
        ("promotion", true, |mf| {
            mf.promote(&[NonTrimmed], Unreadable).unwrap();
        }),
        ("a scope", true, |mf| mf.set_scope(vec![(0, 0x1000)])),
        ("no scope", true, |mf| mf.clear_scope()),
    ];
    for (case, moves, step) in steps {
        let before = mf.damage_epoch();
        step(&mut mf);
        let after = mf.damage_epoch();
        assert_eq!(after > before, moves, "{case}: {before} to {after}");
        assert!(after >= before, "{case}");
    }
}

// ── Saving ──

// Derived state (the size, the stats) has to survive too: a writer that dropped the trailing
// extent would round-trip by its entries alone.
#[test]
fn a_saved_map_loads_back_whole_and_is_durable() {
    let mut mf = create(0x1000);
    assert_eq!(mf.saved().entries(), mf.entries(), "saved when created");
    let records = [(0x100, 0x200, Finished), (0x500, 0x100, Unreadable)];
    record_all(&mut mf, &records);
    SYNCED_DIRS.with(|d| d.borrow_mut().clear());
    mf.flush().unwrap();
    // The rename is durable only once its directory is synced.
    SYNCED_DIRS.with(|d| assert_eq!(*d.borrow(), [mf.dir.path()]));
    assert!(!with_suffix(&mf.path(), ".tmp").exists(), "the tmp stayed");

    let text = mf.text();
    for line in [
        "# Rescue Logfile. Created by test\n",
        "# Current pos / status / pass / pass_time\n",
        "0x000000100  0x000000200    +\n",
        "0x000000500  0x000000100    -\n",
    ] {
        assert!(text.contains(line), "no {line:?} in {text}");
    }
    let saved = mf.saved();
    assert_eq!(saved.entries(), mf.entries());
    assert_eq!(saved.total_size(), 0x1000);
    assert_eq!(saved.stats(), mf.stats());
}

// The format against a map an older release (v0.14.0) wrote for damaged UHD media: its 19
// entries are understood exactly, and saving it again reproduces the bytes.
#[test]
fn real_shaped_mapfile_round_trips() {
    const ARCHIVED: &str = "\
# Rescue Logfile. Created by libfreemkv v0.14.0
# Current pos / status / pass / pass_time
0x000000000  ?  1  0
#      pos        size  status
0x000000000  0x34b630000    +
0x34b630000  0x000010000    *
0x34b640000  0x2b0d50000    +
0x5fc390000  0x007010000    *
0x6033a0000  0x000070000    +
0x603410000  0x008000000    *
0x60b410000  0x371030000    +
0x97c440000  0x000010000    *
0x97c450000  0x0001f0000    +
0x97c640000  0x000010000    *
0x97c650000  0x0000c0000    +
0x97c710000  0x001000000    *
0x97d710000  0x000090000    +
0x97d7a0000  0x002000000    *
0x97f7a0000  0x005480000    +
0x984c20000  0x003010000    *
0x987c30000  0x000080000    +
0x987cb0000  0x004000000    *
0x98bcb0000  0xa24550000    +
";
    let mut mf = open(ARCHIVED).unwrap();
    assert_eq!(mf.entries().len(), 19);
    assert_eq!(mf.total_size(), 0x1_3B0_200_000);
    assert_eq!(runs(&mf)[1], (0x34b630000, 0x10000, NonTrimmed));
    mf.record(0, 0x34b630000, Finished).unwrap();
    mf.flush().unwrap();
    assert_eq!(mf.text(), ARCHIVED);
}

// A zero-size map holds no zero-size entry, which would be refused.
#[test]
fn a_zero_size_mapfile_round_trips() {
    let mf = create(0);
    assert!(mf.entries().is_empty());
    let saved = mf.saved();
    assert_eq!((saved.total_size(), saved.entries().len()), (0, 0));
    assert_eq!(saved.stats(), mf.stats());
}

// A map that loads must still be one after our own writer saves it.
#[test]
fn the_largest_map_that_loads_can_be_saved_and_loaded() {
    let total = 128u64 << 30;
    let mut mf = create(total);
    mf.record(total - 4096, 2048, Finished).unwrap();
    mf.flush().unwrap();
    let text = mf.text();
    let lines = text.lines().filter(|l| !l.starts_with('#'));
    let longest = lines.map(|l| l.len() as u64 + 1).max().unwrap();
    let largest = longest * max_entries() as u64 + 4096;
    assert!(largest <= MAX_MAPFILE_BYTES, "{longest} bytes a line");
}

/// Waits until a map saved now is due to be saved again.
fn wait_an_interval() {
    std::thread::sleep(FLUSH_INTERVAL + Duration::from_millis(50));
}

#[test]
fn record_persists_once_the_interval_elapses() {
    let mut mf = create(0x10000);
    wait_an_interval();
    mf.record(0, 0x800, Finished).unwrap();
    assert_eq!(mf.saved().stats().bytes_good, 0x800);
}

// An unpersisted record never reaches disk on its own, however long ago the last persist was;
// only `flush` writes it. Its range contract matches `record`'s.
#[test]
fn an_unpersisted_record_waits_for_flush() {
    let mut mf = create(0x10000);
    assert!(!mf.persist_due_after(FLUSH_INTERVAL));
    wait_an_interval();
    assert!(mf.persist_due_after(FLUSH_INTERVAL));
    assert!(!mf.persist_due_after(FLUSH_INTERVAL * 60));
    mf.record_unpersisted(0, 0x800, Finished).unwrap();
    assert_eq!(mf.saved().stats().bytes_good, 0);
    assert_eq!(mf.stats().bytes_good, 0x800, "the change is in memory");
    mf.record_unpersisted(0x800, 0, Finished).unwrap();
    assert!(mf.record_unpersisted(u64::MAX, 2, Finished).is_err());
    mf.flush().unwrap();
    assert_eq!(mf.saved().stats().bytes_good, 0x800);
    assert_eq!(mf.persists, 1);
}

// A sweep that returns early must not lose records.
#[test]
fn drop_flushes_pending_state() {
    let Scratch { mut map, dir } = create(1000);
    map.record_unpersisted(0, 400, Finished).unwrap();
    drop(map);
    let saved = Mapfile::load(&dir.path().join("out.mapfile")).unwrap();
    assert_eq!(saved.stats().bytes_good, 400);
}

// A crash between the tmp write and the rename leaves a stray tmp: the map on disk is still
// the last complete persist, and the next persist replaces the tmp.
#[test]
fn a_crash_before_the_rename_leaves_the_last_persist_intact() {
    let mut mf = create(0x10000);
    mf.record_unpersisted(0, 0x800, Finished).unwrap();
    mf.flush().unwrap();
    let tmp = with_suffix(&mf.path(), ".tmp");
    std::fs::write(&tmp, "0x0 0x10000 +\ntruncated garb").unwrap();
    assert_eq!(mf.saved().ranges_with(&[Finished]), [(0, 0x800)]);
    mf.record_unpersisted(0x800, 0x800, Finished).unwrap();
    mf.flush().unwrap();
    assert_eq!(mf.saved().stats().bytes_good, 0x1000);
    assert!(!tmp.exists(), "the stray tmp was replaced");
}

// A mapfile given by bare name has an empty parent: the current directory is the one synced.
#[test]
fn a_relative_mapfile_syncs_the_current_directory_on_save() {
    struct Remove(PathBuf);
    impl Drop for Remove {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let name = format!("fmkv-rel-{}.mapfile", std::process::id());
    let file = Remove(PathBuf::from(name));
    Mapfile::create(&file.0, 0x800, "t").unwrap();
    SYNCED_DIRS.with(|d| assert_eq!(d.borrow().last(), Some(&PathBuf::from("."))));
}

// `SYNCED_DIRS` shows that a save calls `sync_dir`; this shows that `sync_dir` flushes, by the
// warning libfreemkv logs for a folder it cannot open (on Windows the flush does nothing).
#[cfg(not(windows))]
#[test]
fn sync_dir_flushes_the_folder_itself() {
    let dir = tempfile::tempdir().unwrap();
    let gone = dir.path().join("gone");
    let log = crate::recovery::sweep_contract_tests::logged(|| sync_dir(&gone));
    assert!(log.contains("failed to fsync directory"), "{log}");
}

#[test]
fn parent_dir_names_the_containing_directory() {
    assert_eq!(parent_dir(Path::new("/a/b")), Some(Path::new("/a")));
    assert_eq!(parent_dir(Path::new("b")), Some(Path::new(".")));
}

// ── Opening ──

#[test]
fn open_or_create_creates_when_absent() {
    let dir = tempfile::tempdir().unwrap();
    let mf = Mapfile::open_or_create(&dir.path().join("new"), 2048, "test").unwrap();
    assert_eq!(runs(&mf), [(0, 2048, NonTried)]);
}

#[test]
fn open_or_create_loads_existing_despite_size_mismatch() {
    let mut mf = create(1000);
    mf.record(0, 500, Finished).unwrap();
    mf.flush().unwrap();
    let reopened = Mapfile::open_or_create(&mf.path(), 999_999, "test").unwrap();
    assert_eq!(reopened.stats().bytes_good, 500);
    assert_eq!(reopened.total_size(), 1000);
}

// Creating over a map that does not parse would destroy the record of what was already read.
#[test]
fn open_or_create_propagates_a_corrupt_file_instead_of_overwriting_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("corrupt");
    let corrupt = "0x0 ? 1 0\n0x0 0x100 +\n0x80 0x100 -\n";
    std::fs::write(&path, corrupt).unwrap();
    let e = Mapfile::open_or_create(&path, 0x100, "test").unwrap_err();
    assert_eq!(invalid_kind(&e), Some("overlap"), "{e}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), corrupt);
}

// Hand-edited, foreign (ddrescue) and cut maps. What no line covers is NonTried, so that a
// resume reads it and a copy is not taken for complete.
#[test]
fn a_map_loads_as_the_runs_its_lines_say() {
    let long_current = format!("0x0 ? 1 0{}\n0x0 0x800 +\n", " x".repeat(10_000));
    let cases: [(&str, &[u8], &[Run]); 16] = [
        (
            "a hole",
            b"0x0 ? 1 0\n0x0 0x100 +\n0x200 0x100 +\n",
            &[
                (0, 0x100, Finished),
                (0x100, 0x100, NonTried),
                (0x200, 0x100, Finished),
            ],
        ),
        (
            "a hole at the start",
            b"0x0 ? 1 0\n0x80 0x100 +\n",
            &[(0, 0x80, NonTried), (0x80, 0x100, Finished)],
        ),
        (
            "a current line",
            b"# Rescue Logfile. Created by test\n0x0 ? 1 0\n0x0 0x100 +\n0x100 0x100 -\n",
            &[(0, 0x100, Finished), (0x100, 0x100, Unreadable)],
        ),
        (
            "no current line",
            b"# Rescue Logfile. Created by test\n0x0 0x200 +\n0x200 0x100 ?\n",
            &[(0, 0x200, Finished), (0x200, 0x100, NonTried)],
        ),
        // A number without `0x` is decimal, as C reads it: as hex it claims sectors never read.
        (
            "no current line and no 0x",
            b"0 200 +\n200 100 ?\n",
            &[(0, 200, Finished), (200, 100, NonTried)],
        ),
        (
            "a hex size that looks like a status",
            b"0 F +\nF 1 -\n",
            &[(0, 15, Finished), (15, 1, Unreadable)],
        ),
        // ddrescue's other current statuses.
        (
            "filling",
            b"0x00100000 F 1\n0x0 0x800 +\n",
            &[(0, 0x800, Finished)],
        ),
        (
            "generating",
            b"0x00100000 G 1\n0x0 0x800 +\n",
            &[(0, 0x800, Finished)],
        ),
        (
            "filling, no pass",
            b"0x0 F\n0x0 0x800 +\n",
            &[(0, 0x800, Finished)],
        ),
        (
            "sweeping",
            b"0x0 % 1\n0x0 0x800 +\n",
            &[(0, 0x800, Finished)],
        ),
        (
            "a long current line",
            long_current.as_bytes(),
            &[(0, 0x800, Finished)],
        ),
        (
            "only comments",
            b"# Rescue Logfile. Created by test\n\n   \n",
            &[],
        ),
        (
            "out of order",
            b"0x0 ? 1 0\n0x200 0x100 -\n0x0 0x200 +\n",
            &[(0, 0x200, Finished), (0x200, 0x100, Unreadable)],
        ),
        (
            "split runs",
            b"0x0 ? 1\n0x0 0x100 +\n0x100 0x100 +\n0x200 0x80 -\n0x280 0x80 -\n0x300 0x100 +\n",
            &[
                (0, 0x200, Finished),
                (0x200, 0x100, Unreadable),
                (0x300, 0x100, Finished),
            ],
        ),
        (
            "comments after the fields",
            b"0x800 ? 1\t# 2048 B\n0x0 0x800 +\t# 0B 2048\n0x800 0x800 - # note\n",
            &[(0, 0x800, Finished), (0x800, 0x800, Unreadable)],
        ),
        (
            "a comment in Latin-1",
            b"# Command line: ddrescue /dev/sr0 Am\xe9lie.iso\n0x0 0x800 +\n",
            &[(0, 0x800, Finished)],
        ),
    ];
    for (case, text, want) in cases {
        let mf = open(text).unwrap_or_else(|e| panic!("{case}: {e}"));
        assert_eq!(runs(&mf), want, "{case}");
        assert_canonical(&mf);
        let sum = |s: SectorStatus| -> u64 {
            let of = want.iter().filter(|r| r.2 == s);
            of.map(|r| r.1).sum()
        };
        let stats = mf.stats();
        assert_eq!(stats.bytes_good, sum(Finished), "{case}");
        assert_eq!(stats.bytes_pending, sum(NonTried), "{case}");
    }
}

// A line skipped instead of refused would hide missing coverage, or the disc the map is of.
#[test]
fn a_damaged_map_is_refused() {
    // Assembled, so that only `parse_legacy_key_lines` spells the legacy prefix.
    let vid = format!(
        "# {}vid: 00112233445566778899aabbccddeezz\n0x0 0x800 +\n",
        "freemkv-"
    );
    let long = format!("0x0 ? 1\n0x0 0x800 +{}\n", " x".repeat(10_000));
    // Too long to be decoded, and no text.
    let mut binary = vec![0xFFu8; (1 << 20) + 2];
    binary[0] = b'#';
    binary.extend_from_slice(b"\n0x0 0x800 +\n");
    let cases: [(&str, &[u8], &str); 19] = [
        ("a range past u64", b"0xfffffffffffffffb 0x10 +\n", "range"),
        (
            "overlap",
            b"0x0 ? 1 0\n0x0 0x100 +\n0x80 0x100 -\n",
            "overlap",
        ),
        ("zero size", b"0x0 0x800 +\n0x800 0x0 -\n", "zero_size"),
        ("not hex", b"0x0 ? 1 0\n0xZZZ 0x100 +\n", "hex"),
        (
            "two fields",
            b"0x0 ? 1\n0x0 0x2800 +\n0x2800 0x800\n",
            "short_line",
        ),
        (
            "one field",
            b"0x0 ? 1\n0x0 0x2800 +\n0x2800\n",
            "short_line",
        ),
        ("four fields", b"0x0 ? 1\n0x0 0x800 + extra\n", "long_line"),
        ("many fields", long.as_bytes(), "long_line"),
        ("unknown status", b"0x0 ? 1 0\n0x0 0x100 ~\n", "status_char"),
        (
            "garbage in the status",
            b"0x0 ? 1\n0x0 0x800 +garbage\n",
            "status_char",
        ),
        ("two statuses", b"0x0 ? 1\n0x0 0x800 +?\n", "status_char"),
        ("a hash in the status", b"0x0 0x800 +#x\n", "status_char"),
        ("a bad byte", b"0x0 0x800 \xff\n", "status_char"),
        ("volume id", vid.as_bytes(), "vid"),
        ("scope", b"# freemkv-scope: zz\n0x0 0x800 ?\n", "scope"),
        (
            "scope, no size",
            b"# freemkv-scope: 0x0\n0x0 0x800 ?\n",
            "scope",
        ),
        (
            "scope, empty size",
            b"# freemkv-scope: 0x0+\n0x0 0x800 ?\n",
            "scope",
        ),
        (
            "scope past u64",
            b"# freemkv-scope: 0xffffffffffffffff+0x2\n0x0 0x800 ?\n",
            "scope",
        ),
        ("a long line of no text", &binary, "too_large"),
    ];
    for (case, text, kind) in cases {
        assert_eq!(refusal(text), Some(kind), "{case}");
    }
}

// A wrong file at the mapfile's path is refused before it is read.
#[test]
fn load_refuses_an_oversized_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("oversized");
    let file = std::fs::File::create(&path).unwrap();
    file.set_len(MAX_MAPFILE_BYTES + 1).unwrap();
    let e = Mapfile::load(&path).unwrap_err();
    assert_eq!(invalid_kind(&e), Some("too_large"), "{e}");
}

// Short lines fit tens of millions of runs under the byte cap, so the runs are capped too.
#[test]
fn a_mapfile_with_too_many_entries_is_refused() {
    let four = "0x0 0x800 +\n0x800 0x800 -\n0x1000 0x800 +\n0x1800 0x800 -\n";
    for (case, cap, text, fits) in [
        ("four runs", 4, four, true),
        (
            "five runs",
            4,
            format!("{four}0x2000 0x800 +\n").as_str(),
            false,
        ),
        (
            "three entries and two gaps",
            4,
            "0x0 0x800 +\n0x1000 0x800 +\n0x2000 0x800 +\n",
            false,
        ),
        (
            "two scope ranges and a run",
            3,
            "# freemkv-scope: 0x0+0x800,0x1000+0x800\n0x0 0x3000 ?\n",
            true,
        ),
        // No data line: only the count taken before the ranges are parsed can refuse it.
        (
            "three scope ranges",
            2,
            "# freemkv-scope: 0x0+0x800,0x1000+0x800,0x2000+0x800\n",
            false,
        ),
    ] {
        ENTRY_CAP.set(Some(cap));
        let refused = refusal(text);
        ENTRY_CAP.set(None);
        let want = (!fits).then_some("too_large");
        assert_eq!(refused, want, "{case}");
    }
}

// ── The headers ──

#[test]
fn a_heading_keeps_its_creator() {
    for (heading, creator) in [
        (
            "# Rescue Logfile. Created by libfreemkv v9.9.9",
            "libfreemkv v9.9.9",
        ),
        (
            "# Mapfile. Created by GNU ddrescue version 1.27",
            "GNU ddrescue version 1.27",
        ),
    ] {
        let mut mf = open(format!("{heading}\n0x0 0x800 ?\n")).unwrap();
        assert_eq!(mf.version, creator);
        mf.record(0, 2048, Finished).unwrap();
        mf.flush().unwrap();
        let said = mf.text().contains(&format!("Created by {creator}\n"));
        assert!(said, "{}", mf.text());
    }
}

// The scope is a comment for ddrescue. Once loaded, a scoped map's never-read rest is not
// pending (it is not this image's job).
#[test]
fn scope_round_trips_and_scopes_the_pending_stats() {
    let mut mf = create(64 * SEC);
    mf.set_scope(vec![(32 * SEC, 8 * SEC), (0, 8 * SEC), (4 * SEC, 2 * SEC)]);
    mf.record(0, 8 * SEC, Finished).unwrap();
    mf.flush().unwrap();
    let header = "\n# freemkv-scope: 0x0+0x4000,0x10000+0x4000\n";
    assert!(mf.text().contains(header), "{}", mf.text());
    let saved = mf.saved();
    assert_eq!(saved.scope(), Some(&[(0, 0x4000), (0x10000, 0x4000)][..]));
    let st = saved.stats();
    assert_eq!((st.bytes_pending, st.bytes_nontried), (8 * SEC, 8 * SEC));
    assert_eq!(st.bytes_total, 64 * SEC);

    mf.set_scope(vec![(0x1000, 0x10)]);
    mf.flush().unwrap();
    let header = "\n# freemkv-scope: 0x1000+0x10\n";
    assert!(mf.text().contains(header), "{}", mf.text());
    assert_eq!(mf.saved().scope(), Some(&[(0x1000, 0x10)][..]));

    mf.clear_scope();
    assert_eq!(mf.stats().bytes_pending, 56 * SEC, "the rest is pending");
    mf.flush().unwrap();
    assert!(!mf.text().contains("freemkv-scope"), "{}", mf.text());
}

// A scoped stats() is one merge walk over entries and scope, not entries x scope.
#[test]
fn scoped_stats_is_linear_in_entries_plus_scope() {
    const N: u64 = 40_000;
    let mut mf = create(2 * N * SEC);
    mf.entries = (0..2 * N)
        .map(|i| MapEntry {
            pos: i * SEC,
            size: SEC,
            status: if i % 2 == 0 { Finished } else { NonTried },
        })
        .collect();
    mf.stats = Mapfile::compute_stats(&mf.entries, mf.total_size);
    // Scope: the first half of every NonTried run, plus one range spanning two runs.
    let mut scope: Vec<(u64, u64)> = (0..N).map(|i| ((2 * i + 1) * SEC, 1024)).collect();
    scope.push((3 * SEC + 1024, 2 * SEC));
    mf.set_scope(scope);
    let t = Instant::now();
    let st = mf.stats();
    let took = t.elapsed();
    assert_eq!(st.bytes_nontried, N * 1024 + 1024);
    assert_eq!(st.bytes_pending, st.bytes_nontried);
    // Loose enough for a loaded debug runner; a quadratic walk takes seconds.
    assert!(took < Duration::from_secs(1), "stats() took {took:?}");
    mf.dirty = false;
}

// A map of an older release has no stamp.
#[test]
fn the_raw_stamp_survives_a_promotion_and_a_reload() {
    let mut mf = create(8 * SEC);
    assert!(!mf.text().contains("freemkv-raw"), "{}", mf.text());
    assert_eq!(mf.saved().is_raw(), None);
    for (raw, stamp) in [(false, "# freemkv-raw: 0\n"), (true, "# freemkv-raw: 1\n")] {
        mf.set_raw(raw);
        mf.record(0, SEC, NonTrimmed).unwrap();
        mf.record(SEC, SEC, Finished).unwrap();
        mf.promote(&[NonTrimmed], Unreadable).unwrap();
        mf.flush().unwrap();
        assert!(mf.text().contains(stamp), "{}", mf.text());
        assert_eq!(mf.saved().is_raw(), Some(raw));
        assert_eq!(mf.saved().entries(), mf.entries());
    }
}

// The count of units left undecrypted is kept by every save; a damaged one still counts.
#[test]
fn a_blanked_count_survives_a_save() {
    for (value, saved) in [("3", "3"), ("x", "1")] {
        let mut mf = open(format!("# freemkv-blanked: {value}\n0x0 0x1000 +\n")).unwrap();
        mf.record(0, 0x800, Unreadable).unwrap();
        mf.flush().unwrap();
        let line = format!("# freemkv-blanked: {saved}\n");
        assert!(mf.text().contains(&line), "{value}: {}", mf.text());
    }
}

#[test]
fn an_invalid_disc_hash_leaves_the_recorded_one_alone() {
    let mut mf = create(0x800);
    let hash = "ab".repeat(20);
    mf.set_disc_hash(&hash);
    mf.set_disc_hash("not a hash");
    assert_eq!(mf.disc_hash(), Some(hash.as_str()));
}

#[test]
fn many_legacy_key_lines_load_in_linear_time() {
    let mut text = String::new();
    for i in 0..60_000u32 {
        text.push_str(&format!("# freemkv-uk: 1:{i:032x}\n"));
    }
    text.push_str("0x0 0x800 +\n");
    let started = Instant::now();
    let map = open(&text).unwrap();
    let took = started.elapsed();
    assert_eq!(map.legacy_key_fingerprints().len(), 60_000);
    assert!(took < Duration::from_secs(5), "{took:?}");
}

#[test]
fn a_repeated_legacy_key_is_kept_once_in_order() {
    let keys = ["0a", "0b", "0a"].map(|b| format!("# freemkv-uk: 1:{}\n", b.repeat(16)));
    let map = open(format!("{}0x0 0x800 +\n", keys.concat())).unwrap();
    let want = [key_fingerprint(&[0x0a; 16]), key_fingerprint(&[0x0b; 16])];
    assert_eq!(map.legacy_key_fingerprints(), &want);
}

// ── The parts ──

// A swapped letter would misread the state a resume starts from. `is_finished` is the one
// definition of the two status sets.
#[test]
fn statuses_are_ddrescue_s_letters_and_sit_in_the_sets_they_imply() {
    let letters = "?*/-+".chars();
    let statuses = [NonTried, NonTrimmed, NonScraped, Unreadable, Finished];
    for (s, letter) in statuses.into_iter().zip(letters) {
        assert_eq!(s.to_char(), letter);
        let bad = bad_sector_statuses().contains(&s);
        assert_eq!(bad, !s.is_finished(), "{s:?}");
        let damage = damage_sector_statuses().contains(&s);
        assert_eq!(damage, bad && s != NonTried, "{s:?}");
    }
    for c in (0u8..=127).map(char::from) {
        let want = statuses.into_iter().find(|s| s.to_char() == c);
        assert_eq!(SectorStatus::from_char(c), want, "{c:?}");
    }
}

#[test]
fn numbers_parse_as_their_field_says() {
    for (text, want) in [("0x10", 16), ("10", 16), ("0xffffffff", 0xffff_ffff)] {
        assert_eq!(parse_hex(text).unwrap(), want, "{text}");
    }
    // As C reads integers, but for a bare letter.
    for (text, want) in [
        ("0x10", 16),
        ("0X10", 16),
        ("10", 10),
        ("010", 8),
        ("0", 0),
        ("F", 15),
    ] {
        assert_eq!(parse_number(text).unwrap(), want, "{text}");
    }
    for e in [parse_hex("0xzz"), parse_number("0xzz")] {
        assert_eq!(invalid_kind(&e.unwrap_err()), Some("hex"));
    }
}

#[test]
fn a_key_line_holds_sixteen_hex_bytes() {
    let mixed = [
        0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF, 0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88,
        0x99,
    ];
    for (text, want) in [
        ("aabbccddeeff00112233445566778899".to_string(), Some(mixed)),
        (
            "0xAABBCCDDEEFF00112233445566778899".to_string(),
            Some(mixed),
        ),
        ("a".repeat(31), None),
        ("a".repeat(33), None),
        // 32 bytes with a character across two hex digits.
        (format!("中{}", "a".repeat(29)), None),
    ] {
        assert_eq!(parse_hex16(&text), want, "{text}");
        assert_eq!(parse_uk_line(&format!("3:{text}")), want.map(|k| (3, k)));
    }
    let key = "1".repeat(32);
    assert_eq!(parse_uk_line(&key), None, "no number");
    assert_eq!(parse_uk_line(&format!("notanumber:{key}")), None);
}

#[test]
fn intersect_keeps_only_the_overlap() {
    let overlap = intersect(&[(0, 100)], &[(10, 5), (90, 20)]);
    assert_eq!(overlap, [(10, 5), (90, 10)]);
    assert!(intersect(&[(0, 10)], &[(10, 5)]).is_empty());
    assert_eq!(merge_byte_ranges(&mut [(5, 5), (0, 5), (20, 0)]), [(0, 10)]);
}

// Many ranges against many scope runs, both directions of overlap, against a brute force.
#[test]
fn intersect_matches_every_pair_overlap() {
    let ranges: Vec<(u64, u64)> = (0..50).map(|i| (i * 100, 60)).collect();
    let scope: Vec<(u64, u64)> = (0..20).map(|i| (i * 250 + 30, 170)).collect();
    let mut brute = Vec::new();
    for &(p, n) in &ranges {
        for &(sp, sn) in &scope {
            let (a, b) = (p.max(sp), (p + n).min(sp + sn));
            if a < b {
                brute.push((a, b - a));
            }
        }
    }
    assert_eq!(intersect(&ranges, &scope), brute);
}

#[test]
fn subtract_keeps_the_head_and_tail_around_each_cut() {
    type Spans<'a> = &'a [(u64, u64)];
    let cases: [(&str, Spans<'_>, Spans<'_>, Spans<'_>); 8] = [
        ("inside", &[(0, 100)], &[(40, 10)], &[(0, 40), (50, 50)]),
        (
            "over either end, and a whole range",
            &[(10, 20), (50, 20), (100, 10)],
            &[(0, 15), (65, 10), (90, 30)],
            &[(15, 15), (50, 15)],
        ),
        (
            "several, and one that touches nothing",
            &[(0, 100)],
            &[(10, 10), (30, 10), (200, 5)],
            &[(0, 10), (20, 10), (40, 60)],
        ),
        ("none", &[(0, 10)], &[], &[(0, 10)]),
        // No empty piece is left.
        ("at the start", &[(10, 5)], &[(10, 2)], &[(12, 3)]),
        ("at the end", &[(10, 5)], &[(13, 2)], &[(10, 3)]),
        ("of one byte", &[(10, 5)], &[(12, 1)], &[(10, 2), (13, 2)]),
        ("exact", &[(10, 5)], &[(10, 5)], &[]),
    ];
    for (case, ranges, cuts, want) in cases {
        assert_eq!(subtract(ranges, cuts), want, "{case}");
    }
}

#[test]
fn a_mapfile_debug_names_its_fields() {
    let text = format!("{:?}", create(0x800).map);
    let named = text.contains("Mapfile") && text.contains("total_size");
    assert!(named, "{text}");
}

// ── Abandoned writers ──

#[test]
fn disowning_prunes_only_dead_writers_and_tracks_the_live_one() {
    let dir = tempfile::tempdir().unwrap();
    let path = |n: &str| dir.path().join(n);
    let disowned = |n: &str| {
        let map = Mapfile::create(&path(n), 0x800, "t").unwrap();
        map.disown_handle().disown();
        map
    };
    drop(disowned("dead.mapfile"));
    let writers = (disowned("live.mapfile"), disowned("other.mapfile"));
    let table = ABANDONED.lock().unwrap();
    let listed = |p: PathBuf| table.iter().any(|(q, _)| *q == canonical(&p));
    assert!(!listed(path("dead.mapfile")), "a dead writer is pruned");
    assert!(listed(path("live.mapfile")), "a live writer stays listed");
    drop(table);
    assert!(abandoned_writer_alive(&path("live.mapfile")));
    assert!(!abandoned_writer_alive(&path("never.mapfile")));
    drop(writers);
}

// After a Stop on a hung mount `disown` must not ask it for anything: the path was resolved
// when the handle was made. Here the link to the folder is gone by then, as the mount would be.
#[cfg(unix)]
#[test]
fn disowning_does_not_need_the_mapfiles_folder() {
    let dir = tempfile::tempdir().unwrap();
    let (real, link) = (dir.path().join("real"), dir.path().join("link"));
    std::fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let map = Mapfile::create(&link.join("d.mapfile"), 0x800, "t").unwrap();
    let disown = map.disown_handle();
    std::fs::remove_file(&link).unwrap();
    disown.disown();
    assert!(abandoned_writer_alive(&real.join("d.mapfile")));
    // The handle keeps the writer listed too.
    drop((map, disown));
    assert!(!abandoned_writer_alive(&real.join("d.mapfile")));
}

// However the later run reaches the mapfile, it finds the writer: through a linked folder,
// with the file deleted meanwhile, or in other letters (one file on many volumes; where it is
// two, the extra match only costs a zero write).
#[test]
fn an_abandoned_writer_is_found_by_any_spelling_of_its_path() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let path = real.join("Disc.iso.mapfile");
    let map = Mapfile::create(&path, 0x800, "t").unwrap();
    map.disown_handle().disown();
    assert!(abandoned_writer_alive(&path));
    assert!(abandoned_writer_alive(&real.join("disc.ISO.mapfile")));
    assert!(!abandoned_writer_alive(&real.join("other.iso.mapfile")));
    let elsewhere = dir.path().join("Disc.iso.mapfile");
    assert!(!abandoned_writer_alive(&elsewhere));
    std::fs::remove_file(&path).unwrap();
    assert!(abandoned_writer_alive(&path), "deleted meanwhile");
    #[cfg(unix)]
    {
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(abandoned_writer_alive(&link.join("Disc.iso.mapfile")));
    }
    drop(map);
}

// Every rip in the process takes the list's lock, so nothing under it may touch a disk.
#[test]
fn no_path_is_resolved_under_the_abandoned_writers_lock() {
    let src = include_str!("mapfile.rs");
    let mut locks = src.split("ABANDONED.lock()").skip(1).peekable();
    assert!(locks.peek().is_some());
    for after in locks {
        let held = after.split_once("\n}").expect("the function ends").0;
        assert!(!held.contains("canonical("), "{held}");
        assert!(!held.contains("fs::"), "{held}");
    }
}
