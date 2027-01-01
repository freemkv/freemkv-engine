use super::{At, Settled, finish_image_names, finish_with, names_undo_path};
use crate::recovery::mapfile::{Mapfile, SectorStatus, mapfile_path_for};
use crate::test_fixtures::{Answer, Calls, Damage, Drive, Fx, K1, mirrored_bd_image, resolve};
use crate::{Held, Job, MultipassOpts, PassHost, Plan, Report, RunWith};
use libfreemkv::keys::{KeyRing, KeyScope};
use libfreemkv::test_util::MetadataMirrorLayout;
use libfreemkv::whole_disc::{DecryptedNames, NamesKept};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

type BeforePatch = Box<dyn FnMut(&Drive, &Path) + Send>;

// A drive whose damage the test switches as the first patch pass starts; `stop` is
// cancelled at the first read after that.
struct Host {
    drive: Drive,
    iso: PathBuf,
    before_patch: BeforePatch,
    stop: Option<libfreemkv::Halt>,
    patching: bool,
}

impl PassHost for Host {
    fn reader(&mut self) -> &mut dyn libfreemkv::SectorSource {
        self
    }
    fn before_patch(&mut self, _pass: u32) {
        self.patching = true;
        (self.before_patch)(&self.drive, &self.iso)
    }
}

impl libfreemkv::SectorSource for Host {
    fn capacity_sectors(&self) -> u32 {
        self.drive.capacity_sectors()
    }
    fn read_sectors(
        &mut self,
        lba: u32,
        count: u16,
        buf: &mut [u8],
        r: bool,
    ) -> libfreemkv::Result<usize> {
        if let Some(stop) = self.stop.as_ref().filter(|_| self.patching) {
            stop.cancel();
        }
        self.drive.read_sectors(lba, count, buf, r)
    }
}

fn fixture() -> (Fx, MetadataMirrorLayout, KeyRing) {
    let (fx, layout) = mirrored_bd_image(&[Some(K1)], 1);
    let keys = resolve(
        &fx,
        KeyScope::WholeDisc,
        &[(Answer::Keydb, &[K1])],
        &Calls::default(),
    )
    .unwrap();
    (fx, layout, keys)
}

fn passes() -> MultipassOpts {
    MultipassOpts {
        max_passes: 2,
        is_iso_output: true,
        ..Default::default()
    }
}

// One recovery of `fx` into `iso` through `run_with`: `damage` from the start,
// `before_patch` between passes; `tweak` adjusts the plan and run, `scope` stages it.
fn try_rip(
    fx: &Fx,
    keys: &KeyRing,
    iso: &Path,
    damage: Damage,
    before_patch: impl FnMut(&Drive, &Path) + Send + 'static,
    tweak: impl FnOnce(&mut Plan, &mut RunWith<'_>),
    scope: Option<&[(u32, u32)]>,
) -> crate::Result<Option<DecryptedNames>> {
    let drive = Drive::new(&fx.img.image);
    drive.set(damage);
    let mut plan = Plan {
        source: "iso:///src.iso".into(),
        dest: format!("iso://{}", iso.display()),
        ..Plan::default()
    };
    let mut probe = RunWith {
        passes: Some(passes()),
        ..RunWith::default()
    };
    tweak(&mut plan, &mut probe);
    let mut host = Host {
        drive,
        iso: iso.to_path_buf(),
        before_patch: Box::new(before_patch),
        stop: probe.halt.clone(),
        patching: false,
    };
    let with = RunWith {
        keys: if plan.raw { None } else { Some(keys.clone()) },
        held: Some(Held::Host {
            disc: &fx.disc,
            host: &mut host,
        }),
        scope,
        ..probe
    };
    match crate::run_with(&plan, with, &crate::NoopSink)? {
        Report::Image { names, .. } => Ok(names),
        other => panic!("an image report, got {other:?}"),
    }
}

fn rip_with(
    fx: &Fx,
    keys: &KeyRing,
    iso: &Path,
    damage: Damage,
    tweak: impl FnOnce(&mut Plan, &mut RunWith<'_>),
    scope: Option<&[(u32, u32)]>,
) -> Option<DecryptedNames> {
    try_rip(fx, keys, iso, damage, |_, _| {}, tweak, scope).expect("the recovery runs")
}

fn rip(
    fx: &Fx,
    keys: &KeyRing,
    iso: &Path,
    damage: Damage,
    before_patch: impl FnMut(&Drive, &Path) + Send + 'static,
) -> Option<DecryptedNames> {
    try_rip(fx, keys, iso, damage, before_patch, |_, _| {}, None).expect("the recovery runs")
}

fn sector(iso: &Path, lba: u32) -> Vec<u8> {
    let bytes = std::fs::read(iso).unwrap();
    bytes[lba as usize * 2048..(lba as usize + 1) * 2048].to_vec()
}

fn source_sector(fx: &Fx, lba: u32) -> &[u8] {
    &fx.img.image[lba as usize * 2048..(lba as usize + 1) * 2048]
}

// Whether the image's root lists folder `name`.
fn lists(iso: &Path, name: &str) -> bool {
    let mut src = libfreemkv::FileSectorSource::open(iso).unwrap();
    let fs = libfreemkv::read_filesystem(&mut src).unwrap();
    fs.find_dir(&format!("/{name}")).is_some()
}

// The AACS folder is `SCAA` now, its key file still `Unit_Key_RO.inf`.
fn renamed(iso: &Path) -> bool {
    let mut src = libfreemkv::FileSectorSource::open(iso).unwrap();
    let fs = libfreemkv::read_filesystem(&mut src).unwrap();
    lists(iso, "SCAA")
        && !lists(iso, "AACS")
        && fs.file_extents(&mut src, "/SCAA/Unit_Key_RO.inf").is_ok()
}

fn status(iso: &Path, lba: u32) -> SectorStatus {
    let map = Mapfile::load(&mapfile_path_for(iso)).unwrap();
    let at = lba as u64 * 2048;
    map.entries()
        .iter()
        .find(|e| e.pos <= at && at < e.pos + e.size)
        .unwrap()
        .status
}

const RENAMED: Option<DecryptedNames> = Some(DecryptedNames::Renamed {
    mirror_sectors_restored: 0,
});

// F1: the sweep cannot read the mirror's root sector, the patch pass can. Renaming per pass
// wrote main with `AACS` and the mirror with `SCAA`; one rename at the end keeps them equal.
#[test]
fn a_mirror_recovered_by_a_later_pass_matches_main() {
    let (fx, layout, keys) = fixture();
    let mirror = layout.mirror_of(layout.root_dir);
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    let names = rip(
        &fx,
        &keys,
        &iso,
        Damage::Range(mirror, mirror + 1),
        |d, _| d.set(Damage::None),
    );
    assert!(sector(&iso, layout.root_dir) == sector(&iso, mirror));
    assert!(renamed(&iso));
    assert_eq!(names, RENAMED);
}

// A mirror sector no pass reads is rebuilt from main, and the mapfile marks it read.
#[test]
fn a_mirror_lost_in_every_pass_is_restored_from_main() {
    let (fx, layout, keys) = fixture();
    let mirror = layout.mirror_of(layout.root_dir);
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    let names = rip(
        &fx,
        &keys,
        &iso,
        Damage::Range(mirror, mirror + 1),
        |_, _| {},
    );
    assert_eq!(
        names,
        Some(DecryptedNames::Renamed {
            mirror_sectors_restored: 1
        })
    );
    assert!(sector(&iso, layout.root_dir) == sector(&iso, mirror));
    assert!(renamed(&iso));
    assert_eq!(status(&iso, mirror), SectorStatus::Finished);
}

// An unreadable main root directory keeps the names and writes nothing; a resume that
// reads it renames.
#[test]
fn a_damaged_main_directory_keeps_the_names_until_a_resume_reads_it() {
    let (fx, layout, keys) = fixture();
    let (main, mirror) = (layout.root_dir, layout.mirror_of(layout.root_dir));
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    let names = rip(&fx, &keys, &iso, Damage::Range(main, main + 1), |_, _| {});
    assert_eq!(
        names,
        Some(DecryptedNames::Kept {
            cause: NamesKept::Damaged
        })
    );
    assert!(
        sector(&iso, mirror) == source_sector(&fx, mirror),
        "mirror untouched"
    );
    assert!(
        sector(&iso, main).iter().all(|&b| b == 0),
        "main never written"
    );
    assert_ne!(status(&iso, main), SectorStatus::Finished);
    assert_ne!(status(&iso, mirror), SectorStatus::NonTried);

    let names = rip(&fx, &keys, &iso, Damage::None, |_, _| {});
    assert_eq!(names, RENAMED);
    assert!(sector(&iso, main) == sector(&iso, mirror));
    assert!(renamed(&iso));
}

// A stopped or wedged recovery is left exactly as its passes wrote it.
#[test]
fn a_stopped_recovery_is_not_renamed() {
    stopped_at_the_patch_pass(false);
}

#[test]
fn a_wedged_recovery_is_not_renamed() {
    stopped_at_the_patch_pass(true);
}

fn stopped_at_the_patch_pass(wedge: bool) {
    let (fx, layout, keys) = fixture();
    let mirror = layout.mirror_of(layout.root_dir);
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    let halt = libfreemkv::Halt::new();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let snap = Arc::clone(&seen);
    let ran = try_rip(
        &fx,
        &keys,
        &iso,
        Damage::Range(mirror, mirror + 1),
        move |d, iso| {
            *snap.lock().unwrap() = std::fs::read(iso).unwrap();
            if wedge {
                d.set(Damage::Transport(mirror, mirror + 1));
            }
        },
        |_, w| w.halt = (!wedge).then_some(halt),
        None,
    );
    assert_eq!(ran.unwrap(), None, "wedge={wedge}");
    assert!(
        std::fs::read(&iso).unwrap() == *seen.lock().unwrap(),
        "wedge={wedge}"
    );
    assert!(lists(&iso, "AACS"), "wedge={wedge}");
}

// A raw copy and a scoped staging image keep the disc's own names.
#[test]
fn raw_and_scoped_copies_are_not_renamed() {
    let (fx, layout, keys) = fixture();
    let dir = tempfile::tempdir().unwrap();
    let raw = dir.path().join("raw.iso");
    let names = rip_with(&fx, &keys, &raw, Damage::None, |p, _| p.raw = true, None);
    assert_eq!(names, None);
    assert!(std::fs::read(&raw).unwrap() == fx.img.image);

    let staged = dir.path().join("staged.iso");
    let all = [(0, fx.disc.image_read_sectors().unwrap())];
    let names = rip_with(&fx, &keys, &staged, Damage::None, |_, _| {}, Some(&all));
    assert_eq!(names, None);
    assert!(sector(&staged, layout.root_dir) == source_sector(&fx, layout.root_dir));
    assert!(
        Mapfile::load(&mapfile_path_for(&staged))
            .unwrap()
            .scope()
            .is_some()
    );
}

// The passes alone, as a run ends before its rename: names as read, a full mapfile.
fn recovered(fx: &Fx, keys: &KeyRing, iso: &Path, damage: Damage) {
    let mut job = Job::new("iso:///src.iso", format!("iso://{}", iso.display()));
    job.keys = Some(keys.clone());
    let drive = Drive::new(&fx.img.image);
    drive.set(damage);
    crate::multipass_rip(
        &fx.disc,
        &mut drive.clone(),
        iso,
        &job,
        &passes(),
        &crate::NoopSink,
    )
    .unwrap();
    assert!(lists(iso, "AACS"));
}

const UNEXPECTED: Option<DecryptedNames> = Some(DecryptedNames::Kept {
    cause: NamesKept::Unexpected,
});

fn write_at(iso: &Path, lba: u32, bytes: &[u8]) {
    use std::io::{Seek, SeekFrom, Write};
    let mut f = std::fs::OpenOptions::new().write(true).open(iso).unwrap();
    f.seek(SeekFrom::Start(lba as u64 * 2048)).unwrap();
    f.write_all(bytes).unwrap();
}

// The image and mapfile bytes, to show a failed rename changed neither.
fn state(iso: &Path) -> (Vec<u8>, Vec<u8>) {
    (
        std::fs::read(iso).unwrap(),
        std::fs::read(mapfile_path_for(iso)).unwrap(),
    )
}

// A rename that cannot open the image changes nothing and leaves no undo.
#[test]
fn an_image_that_cannot_be_opened_is_left_unchanged() {
    let (fx, _, keys) = fixture();
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    recovered(&fx, &keys, &iso, Damage::None);
    let before = state(&iso);
    let names = finish_with(&iso, true, &mut |at| match at {
        At::Open => Err(std::io::Error::other("sharing violation")),
        _ => Ok(true),
    });
    assert_eq!(names, UNEXPECTED);
    assert!(state(&iso) == before);
    assert!(!names_undo_path(&iso).exists());
}

// A write that fails part way restores every sector already written.
#[test]
fn a_failed_write_restores_the_originals() {
    let (fx, layout, keys) = fixture();
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    recovered(&fx, &keys, &iso, Damage::None);
    let before = state(&iso);
    let mirror = layout.mirror_of(layout.root_dir);
    let names = finish_with(&iso, true, &mut |at| match at {
        At::Write(lba) if lba == mirror => Err(std::io::Error::other("EIO")),
        _ => Ok(true),
    });
    assert_eq!(names, UNEXPECTED);
    assert!(state(&iso) == before);
    assert!(!names_undo_path(&iso).exists());
}

// A write that does not take (the mirror's) is caught by reading back and rolled back.
#[test]
fn a_lost_mirror_write_is_detected_and_rolled_back() {
    let (fx, layout, keys) = fixture();
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    recovered(&fx, &keys, &iso, Damage::None);
    let before = state(&iso);
    let mirror = layout.mirror_of(layout.root_dir);
    let names = finish_with(&iso, true, &mut |at| Ok(at != At::Write(mirror)));
    assert_eq!(names, UNEXPECTED);
    assert!(state(&iso) == before);
    assert!(sector(&iso, layout.root_dir) == sector(&iso, mirror));
    assert!(lists(&iso, "AACS"));
}

// A crash part way through the writes leaves the undo; the next rename rolls it back first.
#[test]
fn a_crash_mid_write_is_rolled_back_by_the_next_rename() {
    let (fx, layout, keys) = fixture();
    let (main, mirror) = (layout.root_dir, layout.mirror_of(layout.root_dir));
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    recovered(&fx, &keys, &iso, Damage::None);
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        finish_with(&iso, true, &mut |at| {
            assert_ne!(at, At::Write(mirror), "crash");
            Ok(true)
        })
    }));
    assert!(crashed.is_err());
    assert!(names_undo_path(&iso).exists());
    assert!(
        sector(&iso, main) != sector(&iso, mirror),
        "torn by the crash"
    );

    assert_eq!(finish_image_names(&iso, true), RENAMED);
    assert!(sector(&iso, main) == sector(&iso, mirror));
    assert!(renamed(&iso));
    assert!(!names_undo_path(&iso).exists());
}

// A crash after the commit, before the undo is dropped: the rebuilt mirror is already marked
// read, so the next run's passes leave it, and the leftover undo is dropped.
#[test]
fn a_committed_rename_survives_a_crash_and_the_next_passes() {
    let (fx, layout, keys) = fixture();
    let (main, mirror) = (layout.root_dir, layout.mirror_of(layout.root_dir));
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    recovered(&fx, &keys, &iso, Damage::Range(mirror, mirror + 1));
    crash_at(&iso, At::Committed);
    assert_eq!(status(&iso, mirror), SectorStatus::Finished);

    let names = rip(&fx, &keys, &iso, Damage::None, |_, _| {});
    assert_eq!(names, RENAMED);
    assert!(sector(&iso, main) == sector(&iso, mirror));
    assert!(renamed(&iso));
    assert_eq!(status(&iso, mirror), SectorStatus::Finished);
    assert!(!names_undo_path(&iso).exists());
}

// A copy that starts the image over (here raw over decrypted) drops a leftover undo instead
// of restoring it into the new image later.
#[test]
fn a_fresh_copy_drops_a_leftover_undo() {
    let (fx, layout, keys) = fixture();
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    recovered(&fx, &keys, &iso, Damage::None);
    let len = std::fs::metadata(&iso).unwrap().len();
    let stale = super::Record {
        lba: layout.root_dir,
        fill: false,
        status: SectorStatus::Finished,
        planned: Box::new([0; 2048]),
        bytes: Box::new([0xAA; 2048]),
    };
    super::write_undo(&names_undo_path(&iso), len, &[stale]).unwrap();
    let names = rip_with(&fx, &keys, &iso, Damage::None, |p, _| p.raw = true, None);
    assert_eq!(names, None);
    assert!(!names_undo_path(&iso).exists());
    assert!(std::fs::read(&iso).unwrap() == fx.img.image);
}

// A mapfile without the raw/decrypted header can't vouch for the image: kept, not renamed.
#[test]
fn a_mapfile_without_the_decrypted_header_is_kept_unexpected() {
    let (fx, _, keys) = fixture();
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    recovered(&fx, &keys, &iso, Damage::None);
    let mf = mapfile_path_for(&iso);
    let text = std::fs::read_to_string(&mf).unwrap();
    let legacy: String = text
        .lines()
        .filter(|l| !l.starts_with("# freemkv-raw:"))
        .map(|l| format!("{l}\n"))
        .collect();
    std::fs::write(&mf, legacy).unwrap();
    let before = state(&iso);
    assert_eq!(finish_image_names(&iso, true), UNEXPECTED);
    assert_eq!(finish_image_names(&iso, false), None);
    assert!(state(&iso) == before);
}

// A one-pass resume whose patch wedges is left as its pass wrote it, as a recovery's is.
#[test]
fn a_one_pass_copy_that_wedges_is_not_renamed() {
    let (fx, layout, keys) = fixture();
    let (clip, _) = fx.clip(0);
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    // A recovery stopped at its patch pass: the clip still retryable, the names as read.
    let stopped = try_rip(
        &fx,
        &keys,
        &iso,
        Damage::Range(clip, clip + 1),
        |_, _| {},
        |_, w| w.halt = Some(libfreemkv::Halt::new()),
        None,
    );
    assert_eq!(stopped.unwrap(), None);
    assert_eq!(status(&iso, layout.root_dir), SectorStatus::Finished);
    let one_pass = |p: &mut Plan, w: &mut RunWith<'_>| {
        p.multipass = true;
        w.passes = None;
    };
    let names = rip_with(
        &fx,
        &keys,
        &iso,
        Damage::Transport(clip, clip + 1),
        one_pass,
        None,
    );
    assert_eq!(names, None);
    assert!(lists(&iso, "AACS"), "never renamed");
}

// A stalled consumer abandoned at a real teardown (`finish_bounded_disowning`, as sweep and
// patch call it) blocks the rename for any later run in the process until it lets go.
#[test]
fn a_live_abandoned_consumer_blocks_the_rename() {
    use crate::recovery::stall_fixtures::Gate;
    use libfreemkv::io::pipeline::{Flow, Pipeline, Sink, WRITE_THROUGH_DEPTH};
    struct Stalled {
        _map: Mapfile,
        gate: Gate,
        entered: Arc<Mutex<bool>>,
    }
    impl Sink<u32> for Stalled {
        type Output = ();
        fn apply(&mut self, _: u32) -> Result<Flow, libfreemkv::Error> {
            *self.entered.lock().unwrap() = true;
            self.gate.wait();
            Ok(Flow::Continue)
        }
        fn close(self) -> Result<(), libfreemkv::Error> {
            Ok(())
        }
    }
    let (fx, _, keys) = fixture();
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    recovered(&fx, &keys, &iso, Damage::None);
    let mf = mapfile_path_for(&iso);
    // The consumer names the mapfile through a symlinked folder; the rename by its real path.
    #[cfg(unix)]
    let named = {
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(dir.path(), &link).unwrap();
        link.join(mf.file_name().unwrap())
    };
    #[cfg(not(unix))]
    let named = mf.clone();
    let map = Mapfile::load(&named).unwrap();
    let disown = map.disown_handle();
    let (gate, entered) = (Gate::shut(), Arc::new(Mutex::new(false)));
    let sink = Stalled {
        _map: map,
        gate: gate.clone(),
        entered: Arc::clone(&entered),
    };
    let pipe = Pipeline::<u32, ()>::spawn(WRITE_THROUGH_DEPTH, sink).unwrap();
    let halt = libfreemkv::Halt::new();
    crate::recovery::send_bounded(&pipe, 1, &halt).unwrap();
    while !*entered.lock().unwrap() {
        std::thread::yield_now();
    }
    halt.cancel();
    assert!(crate::recovery::finish_bounded_disowning(pipe, &halt, &disown).is_err());
    drop(disown);

    let before = state(&iso);
    let names = || {
        let eh = crate::EngineHalt::new(&libfreemkv::Halt::new(), None);
        let copy = crate::CopyResult::new(fx.disc.capacity_bytes, 1, 0, 0, 0, false);
        crate::plan::image_names(&copy, None, &eh, &iso, &fx.disc)
    };
    assert_eq!(names(), UNEXPECTED);
    assert!(state(&iso) == before);
    gate.open();
    let start = std::time::Instant::now();
    while crate::recovery::abandoned_writer_alive(&mf) {
        assert!(start.elapsed().as_secs() < 30, "the consumer never let go");
        std::thread::yield_now();
    }
    assert_eq!(names(), RENAMED);
}

// A rename that crashes at `at`, leaving its undo.
fn crash_at(iso: &Path, at: At) {
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        finish_with(iso, true, &mut |now| {
            assert_ne!(now, at, "crash");
            Ok(true)
        })
    }));
    assert!(crashed.is_err());
    assert!(names_undo_path(iso).exists());
}

// A blanked mirror sector the mapfile marks finished is rebuilt; a crash before the commit
// rolls back both copies, so the next rename starts from a consistent image.
#[test]
fn a_crash_before_commit_rolls_back_a_blank_finished_mirror() {
    let (fx, layout, keys) = fixture();
    let (main, mirror) = (layout.root_dir, layout.mirror_of(layout.root_dir));
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    recovered(&fx, &keys, &iso, Damage::None);
    write_at(&iso, mirror, &[0; 2048]);
    crash_at(&iso, At::Marked);
    assert_eq!(
        finish_image_names(&iso, true),
        Some(DecryptedNames::Renamed {
            mirror_sectors_restored: 1
        })
    );
    assert!(sector(&iso, main) == sector(&iso, mirror));
    assert!(renamed(&iso));
}

// Move the mapfile aside and put a directory in its place: it loads with an error, not NotFound.
fn break_mapfile(iso: &Path) -> PathBuf {
    let mf = mapfile_path_for(iso);
    let aside = mf.with_extension("aside");
    std::fs::rename(&mf, &aside).unwrap();
    std::fs::create_dir(&mf).unwrap();
    aside
}

fn mend_mapfile(iso: &Path, aside: &Path) {
    let mf = mapfile_path_for(iso);
    std::fs::remove_dir(&mf).unwrap();
    std::fs::rename(aside, &mf).unwrap();
}

// A pending rollback of main sectors needs no mapfile: an unreadable one does not drop it.
#[test]
fn a_pending_undo_rolls_back_with_an_unreadable_mapfile() {
    let (fx, layout, keys) = fixture();
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    recovered(&fx, &keys, &iso, Damage::None);
    let original = sector(&iso, layout.root_dir);
    crash_at(&iso, At::Marked);
    let aside = break_mapfile(&iso);
    assert_eq!(super::settle_names_undo(&iso), Settled::Done);
    mend_mapfile(&iso, &aside);
    assert!(sector(&iso, layout.root_dir) == original);
    assert!(lists(&iso, "AACS"));
    assert!(!names_undo_path(&iso).exists());
}

// A rebuilt mirror sector's status can only be reset through the mapfile: while it can't be
// read the bytes are back but the undo is kept, and once it can the sector is unfinished again.
#[test]
fn a_fill_rollback_waits_for_a_readable_mapfile() {
    let (fx, layout, keys) = fixture();
    let mirror = layout.mirror_of(layout.root_dir);
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    recovered(&fx, &keys, &iso, Damage::Range(mirror, mirror + 1));
    let was = status(&iso, mirror);
    assert_ne!(was, SectorStatus::Finished);
    crash_at(&iso, At::Marked);
    assert_eq!(status(&iso, mirror), SectorStatus::Finished, "marked");
    let aside = break_mapfile(&iso);
    assert_eq!(super::settle_names_undo(&iso), Settled::UndoKept);
    assert!(names_undo_path(&iso).exists());
    assert!(lists(&iso, "AACS"), "bytes rolled back");
    mend_mapfile(&iso, &aside);
    assert_eq!(super::settle_names_undo(&iso), Settled::Done);
    assert_eq!(status(&iso, mirror), was);
    assert!(lists(&iso, "AACS"));
}

fn corrupt_undo(iso: &Path) {
    let undo = names_undo_path(iso);
    let mut bytes = std::fs::read(&undo).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xFF;
    std::fs::write(&undo, bytes).unwrap();
}

// A corrupt undo is kept, never guessed at: the rename leaves the image alone, and a
// resumed copy still runs.
#[test]
fn a_corrupt_undo_is_kept_and_the_copy_still_runs() {
    let (fx, _, keys) = fixture();
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    recovered(&fx, &keys, &iso, Damage::None);
    crash_at(&iso, At::Marked);
    corrupt_undo(&iso);
    let before = state(&iso);
    assert_eq!(finish_image_names(&iso, true), UNEXPECTED);
    assert_eq!(finish_image_names(&iso, false), None);
    assert!(state(&iso) == before);
    assert_eq!(rip(&fx, &keys, &iso, Damage::None, |_, _| {}), UNEXPECTED);
    assert!(names_undo_path(&iso).exists());
}

// The image is verified and its fills marked before the commit: a commit or delete that
// fails is not a failed rename, and the leftover undo settles without undoing it.
#[test]
fn a_failed_commit_still_reports_the_verified_rename() {
    let (fx, _, keys) = fixture();
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    recovered(&fx, &keys, &iso, Damage::None);
    let names = finish_with(&iso, true, &mut |at| match at {
        At::Committed => Err(std::io::Error::other("fsync")),
        _ => Ok(true),
    });
    assert_eq!(names, RENAMED);
    assert!(names_undo_path(&iso).exists());
    assert_eq!(super::settle_names_undo(&iso), Settled::Done);
    assert!(renamed(&iso));
    assert!(!names_undo_path(&iso).exists());
}

// The rename's last crash left a pending undo with the rebuilt mirror still unfinished.
fn torn_pending(fx: &Fx, keys: &KeyRing, iso: &Path, mirror: u32) {
    recovered(fx, keys, iso, Damage::Range(mirror, mirror + 1));
    crash_at(iso, At::Marked);
    let mut map = Mapfile::load(&mapfile_path_for(iso)).unwrap();
    map.record(mirror as u64 * 2048, 2048, SectorStatus::NonTrimmed)
        .unwrap();
    map.flush().unwrap();
}

// An undo whose bytes could not be rolled back keeps its sectors out of the passes: no pass
// reads the original mirror back under a renamed main. The next settle rolls it back.
#[test]
fn passes_skip_an_undo_they_could_not_roll_back() {
    let (fx, layout, keys) = fixture();
    let (main, mirror) = (layout.root_dir, layout.mirror_of(layout.root_dir));
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    torn_pending(&fx, &keys, &iso, mirror);
    super::FAIL_RESTORE.with(|f| f.set(true));
    let names = rip(&fx, &keys, &iso, Damage::None, |_, _| {});
    super::FAIL_RESTORE.with(|f| f.set(false));
    assert_eq!(names, UNEXPECTED);
    assert!(sector(&iso, main) == sector(&iso, mirror), "never torn");
    assert_eq!(
        finish_image_names(&iso, true),
        Some(DecryptedNames::Renamed {
            mirror_sectors_restored: 1
        })
    );
    assert!(sector(&iso, main) == sector(&iso, mirror));
    assert!(renamed(&iso));
}

// An unreadable undo hides its sectors, so a pass may tear the image: the rename then never
// claims it renamed, even once the undo is gone.
#[test]
fn a_torn_image_behind_a_corrupt_undo_is_never_reported_renamed() {
    let (fx, layout, keys) = fixture();
    let (main, mirror) = (layout.root_dir, layout.mirror_of(layout.root_dir));
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    torn_pending(&fx, &keys, &iso, mirror);
    corrupt_undo(&iso);
    assert_eq!(rip(&fx, &keys, &iso, Damage::None, |_, _| {}), UNEXPECTED);
    assert!(
        sector(&iso, main) != sector(&iso, mirror),
        "the pass read the mirror back"
    );
    std::fs::remove_file(names_undo_path(&iso)).unwrap();
    assert_eq!(finish_image_names(&iso, true), UNEXPECTED);
}

// An undo that matches neither what it replaced nor what it wrote is another image's: dropped,
// never restored.
#[test]
fn an_undo_for_another_image_is_dropped_unapplied() {
    let (fx, layout, keys) = fixture();
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    recovered(&fx, &keys, &iso, Damage::None);
    let len = std::fs::metadata(&iso).unwrap().len();
    let other = super::Record {
        lba: layout.root_dir,
        fill: false,
        status: SectorStatus::Finished,
        planned: Box::new([0xBB; 2048]),
        bytes: Box::new([0xAA; 2048]),
    };
    super::write_undo(&names_undo_path(&iso), len, &[other]).unwrap();
    let before = state(&iso);
    assert_eq!(super::settle_names_undo(&iso), Settled::Done);
    assert!(state(&iso) == before);
    assert!(!names_undo_path(&iso).exists());
}

// A fresh copy that cannot delete a stale undo still runs; the rename then leaves the image.
#[test]
fn a_fresh_copy_runs_past_an_undo_it_cannot_delete() {
    let (fx, _, keys) = fixture();
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    let undo = names_undo_path(&iso);
    std::fs::create_dir(&undo).unwrap();
    std::fs::write(undo.join("x"), b"x").unwrap();
    let names = rip_with(
        &fx,
        &keys,
        &iso,
        Damage::None,
        |_, w| {
            w.passes = Some(MultipassOpts {
                resume_sweep: Some(false),
                ..passes()
            })
        },
        None,
    );
    assert_eq!(names, UNEXPECTED);
    assert!(lists(&iso, "AACS"));
}

// An undo unread for one run, while a pass read the rebuilt mirror back from the disc, is
// still applied once it reads again: main is rolled back to match that mirror, then renamed.
#[test]
fn an_undo_unread_for_a_run_is_still_applied_after_a_pass_reads_the_mirror() {
    let (fx, layout, keys) = fixture();
    let (main, mirror) = (layout.root_dir, layout.mirror_of(layout.root_dir));
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    torn_pending(&fx, &keys, &iso, mirror);
    let undo = std::fs::read(names_undo_path(&iso)).unwrap();
    corrupt_undo(&iso);
    assert_eq!(rip(&fx, &keys, &iso, Damage::None, |_, _| {}), UNEXPECTED);
    assert!(
        sector(&iso, mirror) == source_sector(&fx, mirror),
        "read back"
    );
    std::fs::write(names_undo_path(&iso), undo).unwrap();
    assert_eq!(super::settle_names_undo(&iso), Settled::Done);
    assert!(sector(&iso, main) == sector(&iso, mirror));
    assert_eq!(status(&iso, mirror), SectorStatus::Finished);
    assert_eq!(finish_image_names(&iso, true), RENAMED);
    assert!(sector(&iso, main) == sector(&iso, mirror));
}

// A write torn by power loss holds part of each version: still this image's, rolled back.
#[test]
fn a_torn_sector_write_is_rolled_back() {
    let (fx, layout, keys) = fixture();
    let main = layout.root_dir;
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    recovered(&fx, &keys, &iso, Damage::None);
    let original = sector(&iso, main);
    crash_at(&iso, At::Marked);
    let mut torn = sector(&iso, main);
    let at = torn
        .iter()
        .zip(&original)
        .position(|(a, b)| a != b)
        .unwrap()
        + 1;
    torn[at..].copy_from_slice(&original[at..]);
    assert!(
        torn != original && torn != sector(&iso, main),
        "torn inside the change"
    );
    write_at(&iso, main, &torn);
    assert_eq!(super::settle_names_undo(&iso), Settled::Done);
    assert!(sector(&iso, main) == original);
    assert!(lists(&iso, "AACS"));
}

fn has_file(iso: &Path, path: &str) -> bool {
    let mut src = libfreemkv::FileSectorSource::open(iso).unwrap();
    let fs = libfreemkv::read_filesystem(&mut src).unwrap();
    fs.file_extents(&mut src, path).is_ok()
}

// An image a 1.8.6 run renamed (`AACS/Unit_Key_RO.bak`), run again: the folder is renamed,
// the `.bak` left as it is.
#[test]
fn a_1_8_6_renamed_image_run_again_gets_the_folder_rename() {
    let (fx, layout, keys) = fixture();
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    recovered(&fx, &keys, &iso, Damage::None);
    let mut bytes = std::fs::read(&iso).unwrap();
    libfreemkv::test_util::rename_key_file_like_1_8_6(&mut bytes);
    std::fs::write(&iso, &bytes).unwrap();
    assert!(has_file(&iso, "/AACS/Unit_Key_RO.bak"));

    let names = rip(&fx, &keys, &iso, Damage::None, |_, _| {});
    assert_eq!(names, RENAMED);
    assert!(lists(&iso, "SCAA") && !lists(&iso, "AACS"));
    assert!(has_file(&iso, "/SCAA/Unit_Key_RO.bak"));
    assert!(!has_file(&iso, "/SCAA/Unit_Key_RO.inf"));
    let (main, mirror) = (layout.root_dir, layout.mirror_of(layout.root_dir));
    assert!(sector(&iso, main) == sector(&iso, mirror));
}

// A pending undo a 1.8.6 rename left (same format; it recorded the key file's sector) is
// rolled back first, then the folder is renamed over the disc's own names.
#[test]
fn a_1_8_6_pending_undo_is_rolled_back_before_the_folder_rename() {
    let (fx, layout, keys) = fixture();
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    recovered(&fx, &keys, &iso, Damage::None);
    let aacs = layout.aacs_dir;
    let original = sector(&iso, aacs);
    let mut old = std::fs::read(&iso).unwrap();
    libfreemkv::test_util::rename_key_file_like_1_8_6(&mut old);
    let planned = old[aacs as usize * 2048..][..2048].to_vec();
    assert!(planned != original);
    let len = std::fs::metadata(&iso).unwrap().len();
    let record = super::Record {
        lba: aacs,
        fill: false,
        status: SectorStatus::Finished,
        planned: Box::new(planned.clone().try_into().unwrap()),
        bytes: Box::new(original.clone().try_into().unwrap()),
    };
    super::write_undo(&names_undo_path(&iso), len, &[record]).unwrap();
    // The 1.8.6 run crashed after writing main, before its commit.
    write_at(&iso, aacs, &planned);
    assert!(has_file(&iso, "/AACS/Unit_Key_RO.bak"));

    assert_eq!(finish_image_names(&iso, true), RENAMED);
    assert!(!names_undo_path(&iso).exists());
    assert!(sector(&iso, aacs) == original);
    assert!(renamed(&iso));
    assert!(!has_file(&iso, "/SCAA/Unit_Key_RO.bak"));
}

// A lock the caller already holds is not taken a second time.
#[test]
fn a_caller_held_image_lock_is_not_taken_again() {
    let (fx, _layout, keys) = fixture();
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("held.iso");
    let mapfile = mapfile_path_for(&iso);
    let _held =
        libfreemkv::io::ArtifactLock::acquire(&iso, &[mapfile.as_path()], &libfreemkv::Halt::new())
            .unwrap();
    let out = try_rip(
        &fx,
        &keys,
        &iso,
        Damage::None,
        |_, _| {},
        |_, with| with.locked = true,
        None,
    );
    assert!(out.is_ok(), "{out:?}");
}

mod unit {
    use super::super::*;
    use crate::recovery::mapfile::{Mapfile, SectorStatus, mapfile_path_for};

    fn rec(lba: u32, fill: bool, status: SectorStatus, planned: u8, bytes: u8) -> Record {
        Record {
            lba,
            fill,
            status,
            planned: Box::new([planned; SECTOR as usize]),
            bytes: Box::new([bytes; SECTOR as usize]),
        }
    }

    #[test]
    fn without_cuts_single_sectors_out_of_ranges() {
        assert_eq!(without(&[(10, 5)], &[]), [(10, 5)]);
        assert_eq!(without(&[(10, 5)], &[12]), [(10, 2), (13, 2)]);
        assert_eq!(without(&[(10, 5)], &[10]), [(11, 4)]);
        assert_eq!(without(&[(10, 5)], &[14]), [(10, 4)]);
        assert_eq!(without(&[(10, 5)], &[9, 15]), [(10, 5)]);
        assert_eq!(without(&[(10, 5)], &[20]), [(10, 5)]);
        assert_eq!(without(&[(10, 5)], &[13, 11]), [(10, 1), (12, 1), (14, 1)]);
        assert_eq!(without(&[(10, 1)], &[10]), []);
        assert_eq!(
            without(&[(0, 2), (10, 3)], &[1, 11]),
            [(0, 1), (10, 1), (12, 1)]
        );
    }

    #[test]
    fn fnv_is_fnv_1a_64() {
        assert_eq!(fnv(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv(b"foobar"), 0x8594_4171_f739_67e8);
    }

    // An undo header with `count` records claimed and a valid checksum, no record bytes.
    fn header(magic: &[u8; 8], state: u8, count: u32) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(magic);
        buf.push(state);
        buf.extend_from_slice(&0u64.to_le_bytes());
        buf.extend_from_slice(&count.to_le_bytes());
        buf.extend_from_slice(&[0; 8]);
        let sum = checksum(&buf);
        buf[HEADER - 8..HEADER].copy_from_slice(&sum.to_le_bytes());
        buf
    }

    #[test]
    fn parse_undo_accepts_exactly_a_header_and_rejects_every_malformation() {
        assert!(parse_undo(&[]).is_none());
        assert!(parse_undo(b"FMKV").is_none());
        let ok = parse_undo(&header(MAGIC, PENDING, 0)).expect("a bare header parses");
        assert_eq!((ok.0, ok.1, ok.2.len()), (PENDING, 0, 0));
        assert!(parse_undo(&header(MAGIC, COMMITTED, 0)).is_some());
        assert!(parse_undo(&header(MAGIC, COMMITTED + 1, 0)).is_none());
        assert!(parse_undo(&header(b"XXXXXXXX", PENDING, 0)).is_none());
        assert!(parse_undo(&header(MAGIC, PENDING, 1)).is_none());
        let mut bad_sum = header(MAGIC, PENDING, 0);
        bad_sum[HEADER - 1] ^= 1;
        assert!(parse_undo(&bad_sum).is_none());
    }

    #[test]
    fn remove_undo_ignores_a_missing_file_and_reports_other_errors() {
        let dir = tempfile::tempdir().unwrap();
        assert!(remove_undo(&dir.path().join("none.names-undo")).is_ok());
        let as_dir = dir.path().join("dir.names-undo");
        std::fs::create_dir(&as_dir).unwrap();
        assert!(remove_undo(&as_dir).is_err());
        let file = dir.path().join("f.names-undo");
        std::fs::write(&file, b"x").unwrap();
        assert!(remove_undo(&file).is_ok() && !file.exists());
    }

    // A 4-sector image whose sector 1 holds `now`, and a pending undo that restores `orig`.
    fn image_with_undo(now: u8, orig: u8) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let iso = dir.path().join("x.iso");
        let mut bytes = vec![0u8; 4 * SECTOR as usize];
        bytes[SECTOR as usize..2 * SECTOR as usize].fill(now);
        std::fs::write(&iso, &bytes).unwrap();
        let records = [rec(1, false, SectorStatus::Finished, now, orig)];
        write_undo(&names_undo_path(&iso), bytes.len() as u64, &records).unwrap();
        (dir, iso)
    }

    fn sector_one(iso: &Path) -> u8 {
        std::fs::read(iso).unwrap()[SECTOR as usize]
    }

    #[test]
    fn a_pending_undo_rolls_the_image_back_and_a_committed_one_does_not() {
        let (_dir, iso) = image_with_undo(0xBB, 0xAA);
        assert_eq!(settle_names_undo(&iso), Settled::Done);
        assert_eq!(sector_one(&iso), 0xAA);
        assert!(!names_undo_path(&iso).exists());

        let (_dir, iso) = image_with_undo(0xBB, 0xAA);
        commit_undo(&names_undo_path(&iso)).unwrap();
        assert_eq!(settle_names_undo(&iso), Settled::Done);
        assert_eq!(sector_one(&iso), 0xBB, "a committed rename is kept");
        assert!(!names_undo_path(&iso).exists());
    }

    #[test]
    fn a_failed_settle_says_why() {
        let (_dir, iso) = image_with_undo(0xBB, 0xAA);
        super::super::FAIL_RESTORE.with(|f| f.set(true));
        let mut settled = Settled::Done;
        let text = crate::recovery::sweep_contract_tests::logged(|| {
            settled = settle_names_undo(&iso);
        });
        super::super::FAIL_RESTORE.with(|f| f.set(false));
        assert_eq!(settled, Settled::Unrestored(vec![1]));
        assert!(text.contains("restore"), "{text}");
    }

    // No real rename writes anything near this many records: a file that large is not read.
    #[test]
    fn an_oversized_undo_is_kept_unread() {
        let dir = tempfile::tempdir().unwrap();
        let iso = dir.path().join("x.iso");
        let bytes = vec![0xBBu8; 4100 * SECTOR as usize];
        std::fs::write(&iso, &bytes).unwrap();
        let records: Vec<Record> = (0..4100)
            .map(|lba| rec(lba, false, SectorStatus::Finished, 0xBB, 0xAA))
            .collect();
        write_undo(&names_undo_path(&iso), bytes.len() as u64, &records).unwrap();
        assert_eq!(settle_names_undo(&iso), Settled::Unknown);
        assert!(
            std::fs::read(&iso).unwrap() == bytes,
            "the image was written"
        );
    }

    #[test]
    fn settling_distinguishes_a_missing_undo_from_an_unreadable_one() {
        let dir = tempfile::tempdir().unwrap();
        let iso = dir.path().join("x.iso");
        assert_eq!(settle_names_undo(&iso), Settled::Done);
        std::fs::create_dir(names_undo_path(&iso)).unwrap();
        assert_eq!(settle_names_undo(&iso), Settled::Unknown);
    }

    #[test]
    fn status_at_finds_the_entry_holding_the_sector() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.mapfile");
        let mut map = Mapfile::create(&path, 200 * SECTOR, "t").unwrap();
        map.record(2 * SECTOR, 2 * SECTOR, SectorStatus::Finished)
            .unwrap();
        assert_eq!(status_at(&map, 3), SectorStatus::Finished);
        assert_eq!(status_at(&map, 2), SectorStatus::Finished);
        assert_eq!(status_at(&map, 4), SectorStatus::NonTried);
        assert_eq!(status_at(&map, 100), SectorStatus::NonTried);
        assert_eq!(status_at(&map, 1), SectorStatus::NonTried);
    }

    #[test]
    fn reset_fills_only_resets_unfinished_rebuilt_sectors() {
        let dir = tempfile::tempdir().unwrap();
        let iso = dir.path().join("x.iso");
        let path = mapfile_path_for(&iso);
        let mut map = Mapfile::create(&path, 4 * SECTOR, "t").unwrap();
        map.record(0, 4 * SECTOR, SectorStatus::Finished).unwrap();
        map.flush().unwrap();
        drop(map);
        let a = rec(1, true, SectorStatus::NonTried, 0, 0);
        let b = rec(2, false, SectorStatus::NonTried, 0, 0);
        let c = rec(3, true, SectorStatus::Finished, 0, 0);
        reset_fills(&iso, &[&a, &b, &c]).unwrap();
        let map = Mapfile::load(&path).unwrap();
        assert_eq!(status_at(&map, 1), SectorStatus::NonTried);
        assert_eq!(status_at(&map, 2), SectorStatus::Finished);
        assert_eq!(status_at(&map, 3), SectorStatus::Finished);
    }

    #[test]
    fn reset_fills_without_a_mapfile_is_a_no_op() {
        let dir = tempfile::tempdir().unwrap();
        let iso = dir.path().join("x.iso");
        let a = rec(1, true, SectorStatus::NonTried, 0, 0);
        assert!(reset_fills(&iso, &[&a]).is_ok());
    }
}

#[test]
fn an_unreadable_mapfile_keeps_the_names_as_unexpected() {
    let (fx, _, keys) = fixture();
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    recovered(&fx, &keys, &iso, Damage::None);
    let _aside = break_mapfile(&iso);
    assert_eq!(finish_image_names(&iso, true), UNEXPECTED);
    std::fs::remove_dir(mapfile_path_for(&iso)).unwrap();
    assert_eq!(finish_image_names(&iso, true), None);
}

#[test]
fn a_failed_rollback_does_not_hide_the_rename_s_error() {
    let (fx, layout, keys) = fixture();
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    recovered(&fx, &keys, &iso, Damage::None);
    let mirror = layout.mirror_of(layout.root_dir);
    super::FAIL_RESTORE.with(|f| f.set(true));
    let text = crate::recovery::sweep_contract_tests::logged(|| {
        finish_with(&iso, true, &mut |at| match at {
            At::Write(lba) if lba == mirror => Err(std::io::Error::other("write EIO")),
            _ => Ok(true),
        });
    });
    super::FAIL_RESTORE.with(|f| f.set(false));
    assert!(text.contains("write EIO"), "{text}");
    assert!(names_undo_path(&iso).exists(), "the undo is kept");
}

#[test]
fn an_undo_whose_folder_cannot_be_synced_is_removed() {
    let (fx, _, keys) = fixture();
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    recovered(&fx, &keys, &iso, Damage::None);
    let before = state(&iso);
    super::FAIL_UNDO_SYNC.with(|f| f.set(true));
    let names = finish_image_names(&iso, true);
    super::FAIL_UNDO_SYNC.with(|f| f.set(false));
    assert_eq!(names, UNEXPECTED);
    assert!(state(&iso) == before);
    assert!(!names_undo_path(&iso).exists(), "the undo was left behind");
}

// The image was resized since the undo was written, so nothing is restored or owed.
#[test]
fn a_dropped_undo_that_cannot_be_deleted_owes_no_status() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    std::fs::write(&iso, vec![7u8; 4096]).unwrap();
    let record = super::Record {
        lba: 0,
        fill: false,
        status: SectorStatus::Finished,
        planned: Box::new([1; 2048]),
        bytes: Box::new([2; 2048]),
    };
    let undo = names_undo_path(&iso);
    super::write_undo(&undo, 2048, &[record]).unwrap();

    super::FAIL_REMOVE.with(|f| f.set(true));
    let settled = super::settle_names_undo(&iso);
    super::FAIL_REMOVE.with(|f| f.set(false));

    assert_eq!(settled, Settled::Done);
    assert!(undo.exists(), "the undo could not be deleted");
    assert_eq!(std::fs::read(&iso).unwrap(), vec![7u8; 4096]);
}

#[cfg(unix)]
#[test]
fn an_image_that_cannot_be_examined_keeps_its_names_as_unexpected() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    std::os::unix::fs::symlink(&iso, &iso).unwrap();
    let unexpected = Some(DecryptedNames::Kept {
        cause: NamesKept::Unexpected,
    });
    assert_eq!(finish_image_names(&iso, true), unexpected);
    assert_eq!(finish_image_names(&iso, false), None);
    assert_eq!(finish_image_names(&dir.path().join("x.iso"), true), None);
    assert_eq!(finish_image_names(dir.path(), true), None);
}
