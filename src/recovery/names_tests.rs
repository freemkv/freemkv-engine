use super::{At, Record, Settled, finish_image_names, finish_with, names_undo_path, write_undo};
use super::{FAIL_REMOVE, FAIL_RESTORE, FAIL_UNDO_SYNC, settle_names_undo};
use crate::recovery::mapfile::{
    MapEntry, Mapfile,
    SectorStatus::{self, Finished, NonTried, NonTrimmed},
    mapfile_path_for,
};
use crate::recovery::sweep_contract_tests::logged;
use crate::test_fixtures::{Answer, Calls, Damage, Drive, Fx, K1, mirrored_bd_image, resolve};
use crate::{Held, Job, MultipassOpts, NoopSink, PassHost, Plan, Report, RunWith};
use libfreemkv::keys::{KeyRing, KeyScope};
use libfreemkv::test_util::rename_key_file_like_1_8_6;
use libfreemkv::whole_disc::{DecryptedNames, NamesKept};
use std::io::Error;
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

fn passes() -> MultipassOpts {
    MultipassOpts {
        max_passes: 2,
        is_iso_output: true,
        ..Default::default()
    }
}

/// A keyed disc with a metadata mirror, and its image in a directory of its own.
struct Rip {
    fx: Fx,
    keys: KeyRing,
    /// The sector of the root directory, and its copy in the mirror.
    main: u32,
    mirror: u32,
    aacs_dir: u32,
    iso: PathBuf,
    dir: tempfile::TempDir,
}

/// Nothing copied yet.
fn start() -> Rip {
    let (fx, layout) = mirrored_bd_image(&[Some(K1)], 1);
    let keydb = [(Answer::Keydb, &[K1][..])];
    let dir = tempfile::tempdir().unwrap();
    Rip {
        keys: resolve(&fx, KeyScope::WholeDisc, &keydb, &Calls::default()).unwrap(),
        main: layout.root_dir,
        mirror: layout.mirror_of(layout.root_dir),
        aacs_dir: layout.aacs_dir,
        iso: dir.path().join("d.iso"),
        dir,
        fx,
    }
}

/// The passes alone, as a run ends before its rename: names as read, a full mapfile.
fn recovered() -> Rip {
    let r = start();
    r.recover(Damage::None);
    r
}

/// As [`recovered`], but no pass could read the mirror's root directory.
fn recovered_without_mirror() -> Rip {
    let r = start();
    r.recover(r.mirror_damage());
    r
}

impl Rip {
    fn mirror_damage(&self) -> Damage {
        Damage::Range(self.mirror, self.mirror + 1)
    }

    fn recover(&self, damage: Damage) {
        let mut job = Job::new("iso:///src.iso", format!("iso://{}", self.iso.display()));
        job.keys = Some(self.keys.clone());
        let mut drive = Drive::new(&self.fx.img.image);
        drive.set(damage);
        let disc = &self.fx.disc;
        crate::multipass_rip(disc, &mut drive, &self.iso, &job, &passes(), &NoopSink).unwrap();
        assert!(self.lists("AACS"));
    }

    /// One recovery through `run_with`: `damage` from the start, `before_patch` between passes;
    /// `tweak` adjusts the plan and run, `scope` stages it.
    fn run(
        &self,
        damage: Damage,
        before_patch: impl FnMut(&Drive, &Path) + Send + 'static,
        tweak: impl FnOnce(&mut Plan, &mut RunWith<'_>),
        scope: Option<&[(u32, u32)]>,
    ) -> Option<DecryptedNames> {
        let drive = Drive::new(&self.fx.img.image);
        drive.set(damage);
        let mut plan = Plan {
            source: "iso:///src.iso".into(),
            dest: format!("iso://{}", self.iso.display()),
            ..Plan::default()
        };
        let mut probe = RunWith {
            passes: Some(passes()),
            ..RunWith::default()
        };
        tweak(&mut plan, &mut probe);
        let mut host = Host {
            drive,
            iso: self.iso.clone(),
            before_patch: Box::new(before_patch),
            stop: probe.halt.clone(),
            patching: false,
        };
        let with = RunWith {
            keys: (!plan.raw).then(|| self.keys.clone()),
            held: Some(Held::Host {
                disc: &self.fx.disc,
                host: &mut host,
            }),
            scope,
            ..probe
        };
        match crate::run_with(&plan, with, &NoopSink).expect("the recovery runs") {
            Report::Image { names, .. } => names,
            other => panic!("an image report, got {other:?}"),
        }
    }

    fn rip(&self, damage: Damage) -> Option<DecryptedNames> {
        self.run(damage, |_, _| {}, |_, _| {}, None)
    }

    fn raw_copy(&self) -> Option<DecryptedNames> {
        self.run(Damage::None, |_, _| {}, |plan, _| plan.raw = true, None)
    }

    fn rename(&self) -> Option<DecryptedNames> {
        finish_image_names(&self.iso, true)
    }

    fn settle(&self) -> Settled {
        settle_names_undo(&self.iso)
    }

    /// A rename that crashes at `at`, leaving its undo.
    fn crash_at(&self, at: At) {
        let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            finish_with(&self.iso, true, &mut |now| {
                assert_ne!(now, at, "crash");
                Ok(true)
            })
        }));
        assert!(crashed.is_err());
        assert!(self.undo().exists());
    }

    fn undo(&self) -> PathBuf {
        names_undo_path(&self.iso)
    }

    /// Leaves an undo that wrote `planned` over `bytes` at `lba`.
    fn leave_undo(&self, lba: u32, planned: [u8; 2048], bytes: [u8; 2048]) {
        let record = Record {
            lba,
            fill: false,
            status: Finished,
            planned: Box::new(planned),
            bytes: Box::new(bytes),
        };
        let len = std::fs::metadata(&self.iso).unwrap().len();
        write_undo(&self.undo(), len, &[record]).unwrap();
    }

    fn corrupt_undo(&self) {
        let mut bytes = std::fs::read(self.undo()).unwrap();
        *bytes.last_mut().unwrap() ^= 0xFF;
        std::fs::write(self.undo(), bytes).unwrap();
    }

    fn image(&self) -> Vec<u8> {
        std::fs::read(&self.iso).unwrap()
    }

    fn map_path(&self) -> PathBuf {
        mapfile_path_for(&self.iso)
    }

    fn map(&self) -> Mapfile {
        Mapfile::load(&self.map_path()).unwrap()
    }

    /// The image and mapfile bytes, to show that neither changed.
    fn state(&self) -> (Vec<u8>, Vec<u8>) {
        (self.image(), std::fs::read(self.map_path()).unwrap())
    }

    fn sector(&self, lba: u32) -> [u8; 2048] {
        sector_of(&self.image(), lba)
    }

    fn write_at(&self, lba: u32, bytes: &[u8; 2048]) {
        let mut image = self.image();
        image[lba as usize * 2048..][..2048].copy_from_slice(bytes);
        std::fs::write(&self.iso, image).unwrap();
    }

    fn in_step(&self) -> bool {
        self.sector(self.main) == self.sector(self.mirror)
    }

    fn status(&self, lba: u32) -> SectorStatus {
        let (map, at) = (self.map(), u64::from(lba) * 2048);
        let holds = |e: &&MapEntry| e.pos <= at && at < e.pos + e.size;
        map.entries().iter().find(holds).unwrap().status
    }

    /// Whether the image's root lists folder `name`.
    fn lists(&self, name: &str) -> bool {
        let mut src = libfreemkv::FileSectorSource::open(&self.iso).unwrap();
        let fs = libfreemkv::read_filesystem(&mut src).unwrap();
        fs.find_dir(&format!("/{name}")).is_some()
    }

    fn has_file(&self, path: &str) -> bool {
        let mut src = libfreemkv::FileSectorSource::open(&self.iso).unwrap();
        let fs = libfreemkv::read_filesystem(&mut src).unwrap();
        fs.file_extents(&mut src, path).is_ok()
    }

    /// The AACS folder is `SCAA` now, its key file still `Unit_Key_RO.inf`, in both copies.
    fn is_renamed(&self) -> bool {
        self.lists("SCAA")
            && !self.lists("AACS")
            && self.has_file("/SCAA/Unit_Key_RO.inf")
            && self.in_step()
    }

    /// Moves the mapfile aside and puts a directory in its place: it loads with an error, not
    /// NotFound.
    fn break_map(&self) -> PathBuf {
        let aside = self.dir.path().join("aside");
        std::fs::rename(self.map_path(), &aside).unwrap();
        std::fs::create_dir(self.map_path()).unwrap();
        aside
    }

    fn mend_map(&self, aside: &Path) {
        std::fs::remove_dir(self.map_path()).unwrap();
        std::fs::rename(aside, self.map_path()).unwrap();
    }
}

fn sector_of(image: &[u8], lba: u32) -> [u8; 2048] {
    image[lba as usize * 2048..][..2048].try_into().unwrap()
}

// `f` with the step behind `flag` failing.
fn failing<T>(
    flag: &'static std::thread::LocalKey<std::cell::Cell<bool>>,
    f: impl FnOnce() -> T,
) -> T {
    flag.set(true);
    let out = f();
    flag.set(false);
    out
}

fn renamed_restoring(mirror_sectors_restored: u32) -> Option<DecryptedNames> {
    Some(DecryptedNames::Renamed {
        mirror_sectors_restored,
    })
}

const RENAMED: Option<DecryptedNames> = Some(DecryptedNames::Renamed {
    mirror_sectors_restored: 0,
});
const UNEXPECTED: Option<DecryptedNames> = Some(DecryptedNames::Kept {
    cause: NamesKept::Unexpected,
});

// ── After the last pass ──

// F1: the sweep cannot read the mirror's root sector, the patch pass can. Renaming per pass
// wrote main with `AACS` and the mirror with `SCAA`; one rename at the end keeps them equal.
#[test]
fn a_mirror_recovered_by_a_later_pass_matches_main() {
    let r = start();
    let heal = |drive: &Drive, _: &Path| drive.set(Damage::None);
    let names = r.run(r.mirror_damage(), heal, |_, _| {}, None);
    assert_eq!(names, RENAMED);
    assert!(r.is_renamed());
}

// A mirror sector no pass reads is rebuilt from main, and the mapfile marks it read.
#[test]
fn a_mirror_lost_in_every_pass_is_restored_from_main() {
    let r = start();
    assert_eq!(r.rip(r.mirror_damage()), renamed_restoring(1));
    assert!(r.is_renamed());
    assert_eq!(r.status(r.mirror), Finished);
}

// An unreadable main root directory keeps the names and writes nothing; a resume that
// reads it renames.
#[test]
fn a_damaged_main_directory_keeps_the_names_until_a_resume_reads_it() {
    let r = start();
    let damaged = Some(DecryptedNames::Kept {
        cause: NamesKept::Damaged,
    });
    assert_eq!(r.rip(Damage::Range(r.main, r.main + 1)), damaged);
    let source = sector_of(&r.fx.img.image, r.mirror);
    assert!(r.sector(r.mirror) == source, "mirror untouched");
    assert!(r.sector(r.main) == [0; 2048], "main never written");
    assert_ne!(r.status(r.main), Finished);
    assert_ne!(r.status(r.mirror), NonTried);

    assert_eq!(r.rip(Damage::None), RENAMED);
    assert!(r.is_renamed());
}

// A stopped or wedged recovery is left exactly as its passes wrote it.
#[test]
fn a_recovery_that_ends_early_is_not_renamed() {
    for wedge in [false, true] {
        let r = start();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (snap, mirror) = (Arc::clone(&seen), r.mirror);
        let before_patch = move |drive: &Drive, iso: &Path| {
            *snap.lock().unwrap() = std::fs::read(iso).unwrap();
            if wedge {
                drive.set(Damage::Transport(mirror, mirror + 1));
            }
        };
        let halt = (!wedge).then(libfreemkv::Halt::new);
        let names = r.run(r.mirror_damage(), before_patch, |_, w| w.halt = halt, None);
        assert_eq!(names, None, "wedge={wedge}");
        assert!(r.image() == *seen.lock().unwrap(), "wedge={wedge}");
        assert!(r.lists("AACS"), "wedge={wedge}");
    }
}

// A one-pass resume whose patch wedges is left as its pass wrote it, as a recovery's is.
#[test]
fn a_one_pass_copy_that_wedges_is_not_renamed() {
    let r = start();
    let (clip, _) = r.fx.clip(0);
    // A recovery stopped at its patch pass: the clip still retryable, the names as read.
    let stop = |_: &mut Plan, w: &mut RunWith<'_>| w.halt = Some(libfreemkv::Halt::new());
    let stopped = r.run(Damage::Range(clip, clip + 1), |_, _| {}, stop, None);
    assert_eq!(stopped, None);
    assert_eq!(r.status(r.main), Finished);
    let one_pass = |plan: &mut Plan, w: &mut RunWith<'_>| {
        plan.multipass = true;
        w.passes = None;
    };
    let wedge = Damage::Transport(clip, clip + 1);
    assert_eq!(r.run(wedge, |_, _| {}, one_pass, None), None);
    assert!(r.lists("AACS"), "never renamed");
}

// A raw copy and a scoped staging image keep the disc's own names.
#[test]
fn raw_and_scoped_copies_are_not_renamed() {
    let raw = start();
    assert_eq!(raw.raw_copy(), None);
    assert!(raw.image() == raw.fx.img.image);

    let staged = start();
    let all = [(0, staged.fx.disc.image_read_sectors().unwrap())];
    let names = staged.run(Damage::None, |_, _| {}, |_, _| {}, Some(&all));
    assert_eq!(names, None);
    let source = sector_of(&staged.fx.img.image, staged.main);
    assert!(staged.sector(staged.main) == source);
    assert!(staged.map().scope().is_some());
}

// A lock the caller already holds is not taken a second time.
#[test]
fn a_caller_held_image_lock_is_not_taken_again() {
    let r = start();
    let (map, halt) = (r.map_path(), libfreemkv::Halt::new());
    let _held = libfreemkv::io::ArtifactLock::acquire(&r.iso, &[map.as_path()], &halt).unwrap();
    r.run(Damage::None, |_, _| {}, |_, with| with.locked = true, None);
}

// ── A rename that fails ──

// It changes nothing and leaves no undo, whichever step fails: a write that does not take is
// found by reading back.
#[test]
fn a_failed_rename_leaves_the_image_as_it_was() {
    let r = recovered();
    let before = r.state();
    let unchanged = |case: &str, names: Option<DecryptedNames>| {
        assert_eq!(names, UNEXPECTED, "{case}");
        assert!(r.state() == before, "{case}");
        assert!(!r.undo().exists(), "{case}");
    };
    let names = finish_with(&r.iso, true, &mut |at| match at {
        At::Open => Err(Error::other("sharing violation")),
        _ => Ok(true),
    });
    unchanged("the image does not open", names);
    let names = finish_with(&r.iso, true, &mut |at| match at {
        At::Write(lba) if lba == r.mirror => Err(Error::other("EIO")),
        _ => Ok(true),
    });
    unchanged("the second write fails", names);
    let names = finish_with(&r.iso, true, &mut |at| Ok(at != At::Write(r.mirror)));
    unchanged("the second write is lost", names);
    let names = failing(&FAIL_UNDO_SYNC, || r.rename());
    unchanged("the undo's folder cannot be synced", names);
}

#[test]
fn a_failed_rollback_does_not_hide_the_rename_s_error() {
    let r = recovered();
    let text = logged(|| {
        failing(&FAIL_RESTORE, || {
            finish_with(&r.iso, true, &mut |at| match at {
                At::Write(lba) if lba == r.mirror => Err(Error::other("write EIO")),
                _ => Ok(true),
            })
        });
    });
    assert!(text.contains("write EIO"), "{text}");
    assert!(r.undo().exists(), "the undo is kept");
}

// The image is verified and its fills marked before the commit: a commit or delete that
// fails is not a failed rename, and the leftover undo settles without undoing it.
#[test]
fn a_failed_commit_still_reports_the_verified_rename() {
    let r = recovered();
    let names = finish_with(&r.iso, true, &mut |at| match at {
        At::Committed => Err(Error::other("fsync")),
        _ => Ok(true),
    });
    assert_eq!(names, RENAMED);
    assert!(r.undo().exists());
    assert_eq!(r.settle(), Settled::Done);
    assert!(r.is_renamed());
    assert!(!r.undo().exists());
}

// A mapfile without the raw/decrypted header can't vouch for the image: kept, not renamed.
#[test]
fn a_mapfile_without_the_decrypted_header_is_kept_unexpected() {
    let r = recovered();
    let text = std::fs::read_to_string(r.map_path()).unwrap();
    let lines = text.split_inclusive('\n');
    let legacy: String = lines.filter(|l| !l.starts_with("# freemkv-raw:")).collect();
    assert_ne!(legacy, text);
    std::fs::write(r.map_path(), legacy).unwrap();
    let before = r.state();
    assert_eq!(r.rename(), UNEXPECTED);
    assert_eq!(finish_image_names(&r.iso, false), None);
    assert!(r.state() == before);
}

#[test]
fn an_unreadable_mapfile_keeps_the_names_as_unexpected() {
    let r = recovered();
    r.break_map();
    assert_eq!(r.rename(), UNEXPECTED);
    std::fs::remove_dir(r.map_path()).unwrap();
    assert_eq!(r.rename(), None);
}

#[cfg(unix)]
#[test]
fn an_image_that_cannot_be_examined_keeps_its_names_as_unexpected() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    std::os::unix::fs::symlink(&iso, &iso).unwrap();
    assert_eq!(finish_image_names(&iso, true), UNEXPECTED);
    assert_eq!(finish_image_names(&iso, false), None);
    assert_eq!(finish_image_names(&dir.path().join("x.iso"), true), None);
    assert_eq!(finish_image_names(dir.path(), true), None);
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
    let r = recovered();
    let mf = r.map_path();
    // The consumer names the mapfile through a symlinked folder; the rename by its real path.
    #[cfg(unix)]
    let named = {
        let link = r.dir.path().join("link");
        std::os::unix::fs::symlink(r.dir.path(), &link).unwrap();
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

    let before = r.state();
    let names = || {
        let eh = crate::EngineHalt::new(&libfreemkv::Halt::new(), None);
        let copy = crate::CopyResult::new(r.fx.disc.capacity_bytes, 1, 0, 0, 0, false);
        crate::plan::image_names(&copy, None, &eh, &r.iso, &r.fx.disc)
    };
    assert_eq!(names(), UNEXPECTED);
    assert!(r.state() == before);
    gate.open();
    let start = std::time::Instant::now();
    while crate::recovery::abandoned_writer_alive(&mf) {
        assert!(start.elapsed().as_secs() < 30, "the consumer never let go");
        std::thread::yield_now();
    }
    assert_eq!(names(), RENAMED);
}

// ── The undo a crash leaves ──

// A crash part way through the writes leaves the undo; the next rename rolls it back first.
#[test]
fn a_crash_mid_write_is_rolled_back_by_the_next_rename() {
    let r = recovered();
    r.crash_at(At::Write(r.mirror));
    assert!(!r.in_step(), "torn by the crash");
    assert_eq!(r.rename(), RENAMED);
    assert!(r.is_renamed());
    assert!(!r.undo().exists());
}

// A crash after the commit, before the undo is dropped: the rebuilt mirror is already marked
// read, so the next run's passes leave it, and the leftover undo is dropped.
#[test]
fn a_committed_rename_survives_a_crash_and_the_next_passes() {
    let r = recovered_without_mirror();
    r.crash_at(At::Committed);
    assert_eq!(r.status(r.mirror), Finished);
    assert_eq!(r.rip(Damage::None), RENAMED);
    assert!(r.is_renamed());
    assert_eq!(r.status(r.mirror), Finished);
    assert!(!r.undo().exists());
}

// A blanked mirror sector the mapfile marks finished is rebuilt; a crash before the commit
// rolls back both copies, so the next rename starts from a consistent image.
#[test]
fn a_crash_before_commit_rolls_back_a_blank_finished_mirror() {
    let r = recovered();
    r.write_at(r.mirror, &[0; 2048]);
    r.crash_at(At::Marked);
    assert_eq!(r.rename(), renamed_restoring(1));
    assert!(r.is_renamed());
}

// A write torn by power loss holds part of each version: still this image's, rolled back.
#[test]
fn a_torn_sector_write_is_rolled_back() {
    let r = recovered();
    let original = r.sector(r.main);
    r.crash_at(At::Marked);
    let written = r.sector(r.main);
    let changed = |(a, b): (&u8, &u8)| a != b;
    let at = written.iter().zip(&original).position(changed).unwrap() + 1;
    let mut torn = written;
    torn[at..].copy_from_slice(&original[at..]);
    assert!(torn != original && torn != written, "inside the change");
    r.write_at(r.main, &torn);
    assert_eq!(r.settle(), Settled::Done);
    assert!(r.sector(r.main) == original);
    assert!(r.lists("AACS"));
}

// A pending rollback of main sectors needs no mapfile: an unreadable one does not drop it.
#[test]
fn a_pending_undo_rolls_back_with_an_unreadable_mapfile() {
    let r = recovered();
    let original = r.sector(r.main);
    r.crash_at(At::Marked);
    let aside = r.break_map();
    assert_eq!(r.settle(), Settled::Done);
    r.mend_map(&aside);
    assert!(r.sector(r.main) == original);
    assert!(r.lists("AACS"));
    assert!(!r.undo().exists());
}

// A rebuilt mirror sector's status can only be reset through the mapfile: while it can't be
// read the bytes are back but the undo is kept, and once it can the sector is unfinished again.
#[test]
fn a_fill_rollback_waits_for_a_readable_mapfile() {
    let r = recovered_without_mirror();
    let was = r.status(r.mirror);
    assert_ne!(was, Finished);
    r.crash_at(At::Marked);
    assert_eq!(r.status(r.mirror), Finished, "marked");
    let aside = r.break_map();
    assert_eq!(r.settle(), Settled::UndoKept);
    assert!(r.undo().exists());
    assert!(r.lists("AACS"), "bytes rolled back");
    r.mend_map(&aside);
    assert_eq!(r.settle(), Settled::Done);
    assert_eq!(r.status(r.mirror), was);
    assert!(r.lists("AACS"));
}

// A corrupt undo is kept, never guessed at: the rename leaves the image alone, and a
// resumed copy still runs.
#[test]
fn a_corrupt_undo_is_kept_and_the_copy_still_runs() {
    let r = recovered();
    r.crash_at(At::Marked);
    r.corrupt_undo();
    let before = r.state();
    assert_eq!(r.rename(), UNEXPECTED);
    assert_eq!(finish_image_names(&r.iso, false), None);
    assert!(r.state() == before);
    assert_eq!(r.rip(Damage::None), UNEXPECTED);
    assert!(r.undo().exists());
}

// The rename's last crash left a pending undo with the rebuilt mirror still unfinished.
fn torn_pending() -> Rip {
    let r = recovered_without_mirror();
    r.crash_at(At::Marked);
    let mut map = r.map();
    map.record(u64::from(r.mirror) * 2048, 2048, NonTrimmed)
        .unwrap();
    map.flush().unwrap();
    r
}

// An undo whose bytes could not be rolled back keeps its sectors out of the passes: no pass
// reads the original mirror back under a renamed main. The next settle rolls it back.
#[test]
fn passes_skip_an_undo_they_could_not_roll_back() {
    let r = torn_pending();
    let names = failing(&FAIL_RESTORE, || r.rip(Damage::None));
    assert_eq!(names, UNEXPECTED);
    assert!(r.in_step(), "never torn");
    assert_eq!(r.rename(), renamed_restoring(1));
    assert!(r.is_renamed());
}

// An unreadable undo hides its sectors, so a pass may tear the image: the rename then never
// claims it renamed, even once the undo is gone.
#[test]
fn a_torn_image_behind_a_corrupt_undo_is_never_reported_renamed() {
    let r = torn_pending();
    r.corrupt_undo();
    assert_eq!(r.rip(Damage::None), UNEXPECTED);
    assert!(!r.in_step(), "the pass read the mirror back");
    std::fs::remove_file(r.undo()).unwrap();
    assert_eq!(r.rename(), UNEXPECTED);
}

// An undo unread for one run, while a pass read the rebuilt mirror back from the disc, is
// still applied once it reads again: main is rolled back to match that mirror, then renamed.
#[test]
fn an_undo_unread_for_a_run_is_still_applied_after_a_pass_reads_the_mirror() {
    let r = torn_pending();
    let undo = std::fs::read(r.undo()).unwrap();
    r.corrupt_undo();
    assert_eq!(r.rip(Damage::None), UNEXPECTED);
    let source = sector_of(&r.fx.img.image, r.mirror);
    assert!(r.sector(r.mirror) == source, "read back");
    std::fs::write(r.undo(), undo).unwrap();
    assert_eq!(r.settle(), Settled::Done);
    assert!(r.in_step());
    assert_eq!(r.status(r.mirror), Finished);
    assert_eq!(r.rename(), RENAMED);
    assert!(r.in_step());
}

// ── An undo that is not this image's ──

// A copy that starts the image over (here raw over decrypted) drops a leftover undo instead
// of restoring it into the new image later.
#[test]
fn a_fresh_copy_drops_a_leftover_undo() {
    let r = recovered();
    r.leave_undo(r.main, [0; 2048], [0xAA; 2048]);
    assert_eq!(r.raw_copy(), None);
    assert!(!r.undo().exists());
    assert!(r.image() == r.fx.img.image);
}

// A fresh copy that cannot delete a stale undo still runs; the rename then leaves the image.
#[test]
fn a_fresh_copy_runs_past_an_undo_it_cannot_delete() {
    let r = start();
    std::fs::create_dir(r.undo()).unwrap();
    std::fs::write(r.undo().join("x"), b"x").unwrap();
    let afresh = |_: &mut Plan, w: &mut RunWith<'_>| {
        w.passes = Some(MultipassOpts {
            resume_sweep: Some(false),
            ..passes()
        });
    };
    let names = r.run(Damage::None, |_, _| {}, afresh, None);
    assert_eq!(names, UNEXPECTED);
    assert!(r.lists("AACS"));
}

// An undo that matches neither what it replaced nor what it wrote is another image's: dropped,
// never restored.
#[test]
fn an_undo_for_another_image_is_dropped_unapplied() {
    let r = recovered();
    r.leave_undo(r.main, [0xBB; 2048], [0xAA; 2048]);
    let before = r.state();
    assert_eq!(r.settle(), Settled::Done);
    assert!(r.state() == before);
    assert!(!r.undo().exists());
}

// The image was resized since the undo was written, so nothing is restored or owed.
#[test]
fn a_dropped_undo_that_cannot_be_deleted_owes_no_status() {
    let r = start();
    std::fs::write(&r.iso, [7u8; 2048]).unwrap();
    r.leave_undo(0, [1; 2048], [2; 2048]);
    std::fs::write(&r.iso, [7u8; 4096]).unwrap();
    let settled = failing(&FAIL_REMOVE, || r.settle());
    assert_eq!(settled, Settled::Done);
    assert!(r.undo().exists(), "the undo could not be deleted");
    assert_eq!(r.image(), [7; 4096]);
}

// ── Images of release 1.8.6 ──

// An image a 1.8.6 run renamed (`AACS/Unit_Key_RO.bak`), run again: the folder is renamed,
// the `.bak` left as it is.
#[test]
fn a_1_8_6_renamed_image_run_again_gets_the_folder_rename() {
    let r = recovered();
    let mut bytes = r.image();
    rename_key_file_like_1_8_6(&mut bytes);
    std::fs::write(&r.iso, &bytes).unwrap();
    assert!(r.has_file("/AACS/Unit_Key_RO.bak"));

    assert_eq!(r.rip(Damage::None), RENAMED);
    assert!(r.lists("SCAA") && !r.lists("AACS"));
    assert!(r.has_file("/SCAA/Unit_Key_RO.bak"));
    assert!(!r.has_file("/SCAA/Unit_Key_RO.inf"));
    assert!(r.in_step());
}

// A pending undo a 1.8.6 rename left (same format; it recorded the key file's sector) is
// rolled back first, then the folder is renamed over the disc's own names.
#[test]
fn a_1_8_6_pending_undo_is_rolled_back_before_the_folder_rename() {
    let r = recovered();
    let original = r.sector(r.aacs_dir);
    let mut old = r.image();
    rename_key_file_like_1_8_6(&mut old);
    let planned = sector_of(&old, r.aacs_dir);
    assert!(planned != original);
    r.leave_undo(r.aacs_dir, planned, original);
    // The 1.8.6 run crashed after writing main, before its commit.
    r.write_at(r.aacs_dir, &planned);
    assert!(r.has_file("/AACS/Unit_Key_RO.bak"));

    assert_eq!(r.rename(), RENAMED);
    assert!(!r.undo().exists());
    assert!(r.sector(r.aacs_dir) == original);
    assert!(r.is_renamed());
    assert!(!r.has_file("/SCAA/Unit_Key_RO.bak"));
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
