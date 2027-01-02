use super::*;
use crate::image::scan_hook;
use crate::test_fixtures::{
    Answer, Calls, Fx, K1, K2, audio_title, bd_image, branch_titles, default_flags, disc_of,
    factory, resolve,
};
use crate::{NoopSink, SectorStatus};
use libfreemkv::{Error, MuxOutcome, error};
use std::sync::Mutex;

// A one-title image (its clip encrypted with K1) opened with its keys, and its path.
fn opened_image(dir: &Path) -> (OpenedImage, PathBuf) {
    let fx = bd_image(&[Some(K1)], 1);
    let iso = fx.write(dir, "d.iso");
    let known = OpenImageOptions::known(keys_of(&fx, vec![0], &[K1]));
    let opened = crate::open_image_with(&ImageSource::Iso(iso.clone()), known).unwrap();
    (opened, iso)
}

fn keys_of(fx: &Fx, titles: Vec<usize>, held: &[[u8; 16]]) -> libfreemkv::keys::KeyRing {
    let keydb = [(Answer::Keydb, held)];
    resolve(fx, KeyScope::Titles(titles), &keydb, &Calls::default()).unwrap()
}

fn url(path: &Path) -> String {
    format!("mkv://{}", path.display())
}

// The file a mux to `dest` writes.
fn written_by(dest: &str) -> &Path {
    Path::new(dest.strip_prefix("mkv://").unwrap())
}

fn failed() -> io::Result<MuxOutcome> {
    Err(io::Error::other("E6000: 12"))
}

fn halted() -> io::Result<MuxOutcome> {
    Ok(MuxOutcome {
        halted: true,
        ..outcome(false)
    })
}

// Title 0 through the title loop to `out`, `mux` standing in for its mux.
fn mux_one(
    out: &Path,
    sink: &dyn Sink,
    mux: impl Fn(&str, &dyn Sink) -> io::Result<MuxOutcome>,
) -> RipOutcome {
    let token = Halt::new();
    let halt = EngineHalt::new(&token, None).with_sink(sink);
    let (plan, dest) = (MuxPlan::new(vec![0]), |_: usize| url(out));
    mux_titles(&plan, &dest, sink, &halt, |_, _, dest, sink| {
        mux(dest, sink)
    })
}

// Title 0 of `opened` muxed to `out`.
fn mux_image(opened: &OpenedImage, out: &Path, sink: &dyn Sink) -> RipOutcome {
    mux_image_titles(opened, &MuxPlan::new(vec![0]), &|_| url(out), sink)
}

// What a mux reports once its output, the file `file`, is open.
fn report_open(dest: &str, file: Option<(u64, u64)>, sink: &dyn Sink) {
    let title = &libfreemkv::DiscTitle::empty();
    sink.event(&Event::OutputOpened { dest, title, file });
}

// The output of a mux that got half-way.
fn half_a_title(dest: &str, sink: &dyn Sink) {
    std::fs::write(written_by(dest), b"half a title").unwrap();
    report_open(dest, file_id(written_by(dest)), sink);
}

// Another writer's finished file, renamed to `path`.
fn another_rip_lands(path: &Path) {
    let other = path.with_extension("other");
    std::fs::write(&other, b"another rip").unwrap();
    std::fs::rename(&other, path).unwrap();
}

#[track_caller]
fn assert_failed(r: &RipOutcome) {
    assert!(matches!(r, RipOutcome::Failed { .. }), "{r:?}");
}

#[track_caller]
fn assert_code(e: &io::Error, code: u16) {
    assert_eq!(crate::error_code(e), Some(code), "{e}");
}

fn read(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap()
}

// A folder for a remux to `Movie.mkv`, holding an old one.
fn old_movie() -> (tempfile::TempDir, PathBuf) {
    let (dir, target) = new_movie();
    std::fs::write(&target, b"old").unwrap();
    (dir, target)
}

// As [`old_movie`], with nothing there yet.
fn new_movie() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("Movie.mkv");
    (dir, target)
}

// A remux of a ten-minute title that the mux wrote in full.
fn whole() -> Vec<u8> {
    mkv(600.0, Some(598), 2)
}

// A sink with hooks: `on_start` runs at the title's first cancel poll after its TitleStart
// (inside the mux, before the output opens), which then reports a Stop; `on_opened` runs
// when the mux opens its output.
type Hook<'a> = &'a (dyn Fn() + Sync);
struct Hooked<'a> {
    on_start: Option<Hook<'a>>,
    on_opened: Hook<'a>,
    started: AtomicBool,
    stopped: AtomicBool,
}

impl<'a> Hooked<'a> {
    fn new(on_start: Option<Hook<'a>>, on_opened: Hook<'a>) -> Self {
        Hooked {
            on_start,
            on_opened,
            started: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
        }
    }

    fn stop_at_start(on_start: Hook<'a>) -> Self {
        Hooked::new(Some(on_start), &|| {})
    }
}

impl Sink for Hooked<'_> {
    fn event(&self, e: &Event<'_>) {
        match e {
            Event::TitleStart { .. } => self.started.store(true, Ordering::SeqCst),
            Event::OutputOpened { .. } => (self.on_opened)(),
            _ => {}
        }
    }
    fn should_cancel(&self) -> bool {
        if self.stopped.load(Ordering::SeqCst) {
            return true;
        }
        match self.on_start {
            Some(hook) if self.started.load(Ordering::SeqCst) => {
                hook();
                self.stopped.store(true, Ordering::SeqCst);
                true
            }
            _ => false,
        }
    }
}

// A title stopped before its mux opened the output never deletes the file at its path, even
// one another run is writing meanwhile (its stamp changes) or one that appears there after
// the title started (a concurrent rip to the same path, a stale negative lookup).
#[test]
fn a_title_that_never_opened_its_output_never_deletes_the_file_there() {
    let dir = tempfile::tempdir().unwrap();
    let (opened, _) = opened_image(dir.path());
    let out = dir.path().join("t0.mkv");
    // Another writer grows the file at the path while this title runs.
    std::fs::write(&out, b"another run's").unwrap();
    let grow = || {
        let mut f = std::fs::OpenOptions::new().append(true).open(&out).unwrap();
        f.write_all(b" growing rip").unwrap();
    };
    let r = mux_image(&opened, &out, &Hooked::stop_at_start(&grow));
    assert_eq!(r, RipOutcome::Halted);
    assert_eq!(read(&out), b"another run's growing rip");
    // The path was absent at title start; another writer creates it before the Stop.
    std::fs::remove_file(&out).unwrap();
    let create = || std::fs::write(&out, b"appeared").unwrap();
    let r = mux_image(&opened, &out, &Hooked::stop_at_start(&create));
    assert_eq!(r, RipOutcome::Halted);
    assert_eq!(read(&out), b"appeared");
}

// Through the title loop: a title whose mux opened (so truncated) its output and then failed
// (a write error, no outcome) or stopped removes what it left there, known by its watch.
#[test]
fn a_title_that_opened_its_output_and_then_failed_or_stopped_removes_it() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("t0.mkv");
    for end in [failed, halted] {
        std::fs::write(&out, b"earlier rip").unwrap();
        let r = mux_one(&out, &NoopSink, |dest, sink| {
            half_a_title(dest, sink);
            end()
        });
        assert_eq!(r == RipOutcome::Halted, end().is_ok(), "{r:?}");
        assert!(!out.exists(), "{r:?}: the title's partial is removed");
    }
}

// A title whose mux opened its output removes only that file: one another writer put at the
// path after the open (a finished rip renamed into place) stays when the title fails or stops.
#[test]
fn a_file_replaced_after_the_open_is_never_removed() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("t0.mkv");
    for end in [failed, halted] {
        let r = mux_one(&out, &NoopSink, |dest, sink| {
            half_a_title(dest, sink);
            another_rip_lands(written_by(dest));
            end()
        });
        assert_eq!(r == RipOutcome::Halted, end().is_ok(), "{r:?}");
        assert_eq!(read(&out), b"another rip", "{r:?}");
    }
}

// The watch keeps the identity the mux read from its own handle, not the file at the path
// when the event arrives: one renamed in before a late event stays, and an opening that
// reports no identity removes nothing.
#[test]
fn the_watch_keeps_the_identity_the_mux_reports() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("t0.mkv");
    let late = |dest: &str, sink: &dyn Sink| {
        let path = written_by(dest);
        std::fs::write(path, b"half a title").unwrap();
        let file = file_id(path);
        another_rip_lands(path);
        report_open(dest, file, sink);
        failed()
    };
    assert_failed(&mux_one(&out, &NoopSink, late));
    assert_eq!(read(&out), b"another rip");
    let unknown = |dest: &str, sink: &dyn Sink| {
        std::fs::write(written_by(dest), b"half a title").unwrap();
        report_open(dest, None, sink);
        failed()
    };
    assert_failed(&mux_one(&out, &NoopSink, unknown));
    assert_eq!(read(&out), b"half a title");
}

// A destination that is a symlink is never removed: the link stays (the run did not create
// it), and so does the file the mux wrote through it.
#[cfg(unix)]
#[test]
fn a_symlinked_destination_is_never_removed() {
    let dir = tempfile::tempdir().unwrap();
    let (out, pool) = (dir.path().join("t0.mkv"), dir.path().join("pool.mkv"));
    std::os::unix::fs::symlink(&pool, &out).unwrap();
    let r = mux_one(&out, &NoopSink, |dest, sink| {
        let mut f = std::fs::File::create(written_by(dest)).unwrap();
        f.write_all(b"half a title").unwrap();
        let file = libfreemkv::io::artifact_lock::file_identity_of(&f).ok();
        report_open(dest, file, sink);
        failed()
    });
    assert_failed(&r);
    assert!(std::fs::symlink_metadata(&out).unwrap().is_symlink());
    assert_eq!(read(&pool), b"half a title");
}

// `land_verified` as the legacy `remux_iso` runs it: no op token, the OS primitives.
fn land(
    job: &RemuxJob,
    idx: usize,
    title: &libfreemkv::DiscTitle,
    sink: &dyn Sink,
    mux: impl FnOnce(&str) -> io::Result<MuxOutcome>,
) -> io::Result<RemuxReport> {
    let halt = EngineHalt::new(&Halt::new(), None).with_sink(sink);
    land_verified(job, idx, title, sink, &halt, &OsRemuxIo, mux)
}

// A ten-minute title remuxed to `target` through `rio`.
fn land_through(
    rio: &dyn RemuxIo,
    (target, replace): (&Path, bool),
    sink: &dyn Sink,
    mux: impl FnOnce(&str) -> io::Result<MuxOutcome>,
) -> io::Result<RemuxReport> {
    let halt = EngineHalt::new(&Halt::new(), None).with_sink(sink);
    let job = job(target.to_path_buf(), replace);
    land_verified(&job, 0, &title(600.0), sink, &halt, rio, mux)
}

// A worker that drops its sender without reporting is WorkerLost naming the op (E9081).
#[test]
fn a_lost_worker_is_its_code_naming_the_op() {
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    drop(tx);
    let token = Halt::new();
    let sink = Events::default();
    let halt = EngineHalt::new(&token, None).with_sink(&sink);
    let timing = RemuxTiming::default();
    let beat = LockBeat::new(None, timing.lock_beat, OsRemuxIo.toucher());
    let moved = AtomicU64::new(0);
    let report = |n: u64| activity("verify", n, 1);
    let e = watch_worker(&rx, &moved, &halt, &sink, timing, beat, report).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Other);
    assert_eq!(e.to_string(), "E9081: verify");
}

// ── A hand-built MKV: EBML header, Segment, Info, one track, Cues ──────

pub(super) fn el(id: &[u8], body: &[u8]) -> Vec<u8> {
    let mut out = id.to_vec();
    out.push(0x01);
    out.extend_from_slice(&(body.len() as u64).to_be_bytes()[1..]);
    out.extend_from_slice(body);
    out
}

pub(super) fn mkv(duration_secs: f64, last_cue_secs: Option<u64>, tracks: usize) -> Vec<u8> {
    let mut info = el(&[0x2A, 0xD7, 0xB1], &1_000_000u64.to_be_bytes());
    info.extend(el(&[0x44, 0x89], &(duration_secs * 1000.0).to_be_bytes()));
    info.extend(el(&[0x4D, 0x80], b"freemkv 9.9.9 (gtest)"));
    info.extend(el(&[0x57, 0x41], b"freemkv 9.9.9 (gtest)"));
    // TrackNumber is unique per Matroska; libfreemkv rejects a duplicate.
    let entries: Vec<u8> = (0..tracks)
        .flat_map(|i| {
            let mut entry = el(&[0xD7], &[i as u8 + 1]);
            entry.extend(el(&[0x83], &[1]));
            entry.extend(el(&[0x86], b"V_MPEG4/ISO/AVC"));
            el(&[0xAE], &entry)
        })
        .collect();
    let mut body = el(&[0x15, 0x49, 0xA9, 0x66], &info);
    body.extend(el(&[0x16, 0x54, 0xAE, 0x6B], &entries));
    if let Some(t) = last_cue_secs {
        let point = el(&[0xB3], &(t * 1000).to_be_bytes());
        body.extend(el(&[0x1C, 0x53, 0xBB, 0x6B], &el(&[0xBB], &point)));
    }
    let mut out = el(&[0x1A, 0x45, 0xDF, 0xA3], &[]);
    out.extend(el(&[0x18, 0x53, 0x80, 0x67], &body));
    out
}

pub(super) fn title(duration_secs: f64) -> libfreemkv::DiscTitle {
    libfreemkv::DiscTitle {
        duration_secs,
        ..libfreemkv::DiscTitle::empty()
    }
}

pub(super) fn outcome(completed: bool) -> MuxOutcome {
    MuxOutcome {
        completed,
        halted: false,
        output_opened: true,
        bytes_written: 1,
        errors: 0,
        lost_bytes: 0,
        streams: 1,
        undelivered_streams: Vec::new(),
    }
}

#[derive(Default)]
pub(super) struct Events(pub(super) Mutex<Vec<String>>);
impl Sink for Events {
    fn title_opened(&self, _title: &libfreemkv::DiscTitle) {
        self.0.lock().unwrap().push("title".into());
    }

    fn event(&self, e: &Event<'_>) {
        let s = match e {
            Event::Phase { name } => format!("phase:{name}"),
            Event::TitleStart { idx, .. } => format!("start:{idx}"),
            Event::TitleDone { idx, result, .. } => format!("done:{idx}:{}", result.is_ok()),
            Event::Verify { ok, .. } => format!("verify:{ok}"),
            Event::Replaced { .. } => "replaced".into(),
            Event::OutputOpened { .. } => "opened".into(),
            Event::SourceOpened { .. } => "source".into(),
            Event::Keys { .. } => "keys".into(),
            Event::Pass(_) => "pass".into(),
            Event::Recovery(_) => "recovery".into(),
            Event::TitleSkipped { idx, .. } => format!("skipped:{idx}"),
            Event::TitleFailed { idx, .. } => format!("failed:{idx}"),
        };
        self.0.lock().unwrap().push(s);
    }
}

pub(super) fn job(target: PathBuf, replace: bool) -> RemuxJob {
    RemuxJob {
        iso: ImageSource::Iso("/nonexistent/freemkv/none.iso".into()),
        title: None,
        streams: StreamChoice::default(),
        target,
        replace,
        default_audio_language: None,
    }
}

// A mux stand-in that writes `bytes` where the sink URL points.
pub(super) fn writes(
    bytes: Vec<u8>,
    completed: bool,
) -> impl FnOnce(&str) -> io::Result<MuxOutcome> {
    move |dest| {
        let path = dest.strip_prefix("mkv://").unwrap();
        assert!(
            path.ends_with(".partial"),
            "muxes to the partial file, got {path}"
        );
        std::fs::write(path, bytes)?;
        Ok(outcome(completed))
    }
}

#[cfg(unix)]
#[test]
fn an_unreadable_target_folder_is_refused_not_taken_as_empty() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    // ENOTDIR (a file where the folder should be) holds as root too.
    let file = dir.path().join("file");
    std::fs::write(&file, b"").unwrap();
    let under_file = file.join("Title.mkv");
    let err = refuse_existing(&job(under_file.clone(), false)).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotADirectory);
    assert!(target_present(&under_file).is_err());
    let locked = dir.path().join("locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let target = locked.join("Title").join("Title.mkv");
    let probe = std::fs::symlink_metadata(&target);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    if probe.is_ok() || probe.as_ref().unwrap_err().kind() == io::ErrorKind::NotFound {
        return; // root: permissions are not enforced (ENOTDIR above still ran)
    }
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let refused = refuse_existing(&job(target.clone(), false));
    let present = target_present(&target);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    let err = refused.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    assert!(present.is_err());
}

#[test]
fn verify_accepts_a_runtime_within_slack_and_rejects_a_short_one() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("a.mkv");
    std::fs::write(&p, mkv(7200.0, Some(7195), 1)).unwrap();
    let probe = verify_mkv(&p, &title(7200.0)).unwrap();
    assert_eq!(probe.writing_app.as_deref(), Some("freemkv 9.9.9 (gtest)"));
    // Header claims the full runtime, the Cues show a third of it.
    std::fs::write(&p, mkv(7200.0, Some(2400), 1)).unwrap();
    assert!(verify_mkv(&p, &title(7200.0)).is_err());
    // No Cues: the header Duration is all there is.
    std::fs::write(&p, mkv(100.0, None, 1)).unwrap();
    assert!(verify_mkv(&p, &title(100.0)).is_ok());
    assert!(verify_mkv(&p, &title(200.0)).is_err());
    // A title with no declared duration skips the runtime check.
    assert!(verify_mkv(&p, &title(0.0)).is_ok());
}

// Slack is max(10 s, 2 %) either side, its edge included; a title with a runtime needs a
// finite one.
#[test]
fn verify_runtime_slack_is_the_larger_of_ten_seconds_and_two_percent() {
    let check = |of: f64, last_cue_secs: Option<f64>, duration_secs: Option<f64>| {
        let probe = libfreemkv::MkvProbe {
            tracks: vec![libfreemkv::MkvProbeTrack {
                number: 1,
                kind: libfreemkv::MkvTrackKind::Video,
                codec_id: "V_MPEG4/ISO/AVC".into(),
                language: "und".into(),
            }],
            last_cue_secs,
            duration_secs,
            ..Default::default()
        };
        check_probe(Path::new("a"), &title(of), probe)
    };
    for (title_secs, runtime, ok) in [
        // 2 % of 2 h = 144 s.
        (7200.0, 7200.0 - 143.0, true),
        (7200.0, 7200.0 + 143.0, true),
        (7200.0, 7200.0 - 145.0, false),
        (7200.0, 7200.0 + 145.0, false),
        // 2 % of 100 s = 2 s, so the 10 s floor applies.
        (100.0, 90.0, true),
        (100.0, 110.0, true),
        (100.0, 89.0, false),
        (100.0, 111.0, false),
        (100.0, f64::NAN, false),
        (100.0, f64::INFINITY, false),
    ] {
        let got = check(title_secs, Some(runtime), None).is_ok();
        assert_eq!(got, ok, "{runtime} of {title_secs}");
    }
    let shown = |last_cue| check(100.0, last_cue, None).unwrap_err().to_string();
    assert_eq!(shown(None), "E9077: no-runtime a");
    assert_eq!(shown(Some(f64::NAN)), "E9077: no-runtime a");
    assert_eq!(shown(Some(80.0)), "E9077: runtime-mismatch 80.0/100.0 a");
    assert!(check(100.0, None, Some(100.0)).is_ok(), "header Duration");
}

#[test]
fn verify_rejects_empty_trackless_and_foreign_files() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("a.mkv");
    let shown = |t: f64| verify_mkv(&p, &title(t)).unwrap_err().to_string();
    std::fs::write(&p, b"").unwrap();
    assert_eq!(shown(0.0), format!("E9077: empty {}", p.display()));
    std::fs::write(&p, mkv(10.0, Some(9), 0)).unwrap();
    assert_eq!(shown(10.0), format!("E9077: no-tracks {}", p.display()));
    std::fs::write(&p, vec![0x47u8; 4096]).unwrap();
    assert!(verify_mkv(&p, &title(10.0)).is_err());
    assert!(verify_mkv(&dir.path().join("missing.mkv"), &title(0.0)).is_err());
}

#[test]
fn a_verified_remux_replaces_the_target_atomically() {
    let (_dir, target) = old_movie();
    let sink = Events::default();
    let r = land_through(&OsRemuxIo, (&target, true), &sink, writes(whole(), true)).unwrap();
    assert!(r.replaced);
    assert_eq!(r.writing_app.as_deref(), Some("freemkv 9.9.9 (gtest)"));
    assert_eq!(r.verified.tracks.len(), 2);
    assert_eq!(read(&target), whole());
    assert!(!partial_path(&target).exists());
    let want = "title,phase:mux,start:0,done:0:true,phase:sync,phase:verify,verify:true,\
                phase:replace,replaced";
    assert_eq!(sink.0.lock().unwrap().join(","), want);
}

#[test]
fn a_new_target_lands_without_replace() {
    let (_dir, target) = new_movie();
    let mux = writes(whole(), true);
    let r = land_through(&OsRemuxIo, (&target, false), &NoopSink, mux).unwrap();
    assert!(!r.replaced);
    assert!(target.exists());
    assert!(!partial_path(&target).exists());
}

#[test]
fn a_failed_verify_leaves_the_old_target_and_no_partial() {
    let (_dir, target) = old_movie();
    let sink = Events::default();
    let short = writes(mkv(600.0, Some(120), 1), true);
    let e = land_through(&OsRemuxIo, (&target, true), &sink, short).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    assert_code(&e, error::E_REMUX_VERIFY_FAILED);
    assert_eq!(read(&target), b"old");
    assert!(!partial_path(&target).exists());
    assert!(sink.0.lock().unwrap().contains(&"verify:false".to_string()));
}

#[test]
fn an_existing_target_without_replace_is_refused_before_opening() {
    let (_dir, target) = old_movie();
    let sink = Events::default();
    let e = remux_iso(&job(target.clone(), false), &KeyParams::default(), &sink).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
    assert!(sink.0.lock().unwrap().is_empty(), "nothing was opened");
    assert_eq!(read(&target), b"old");
}

// A sink URL is a String: a non-UTF-8 partial path would mux to a different, lossy name.
#[cfg(unix)]
#[test]
fn a_non_utf8_partial_path_is_refused_before_the_mux() {
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join(std::ffi::OsStr::from_bytes(b"Caf\xe9"));
    let _ = std::fs::create_dir(&folder); // APFS refuses the name; the check comes first
    let target = folder.join("Movie.mkv");
    let mut muxed = false;
    let e = land_through(&OsRemuxIo, (&target, true), &NoopSink, |_| {
        muxed = true;
        Ok(outcome(true))
    })
    .unwrap_err();
    assert_code(&e, error::E_STREAM_URL_INVALID);
    assert!(!muxed);
    assert!(!partial_path(&target).exists());
}

// A `dir://` source muxes through a String URL: a non-UTF-8 folder is refused up front.
#[cfg(unix)]
#[test]
fn a_non_utf8_disc_folder_is_refused_before_opening() {
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join(std::ffi::OsStr::from_bytes(b"Disc\xe9"));
    let mut j = job(dir.path().join("Movie.mkv"), true);
    j.iso = ImageSource::Dir(folder);
    let sink = Events::default();
    let e = remux_iso(&j, &KeyParams::default(), &sink).unwrap_err();
    assert_code(&e, error::E_STREAM_URL_INVALID);
    assert!(sink.0.lock().unwrap().is_empty(), "nothing was opened");
}

// Preflight catches an unknown tag first; a caller that skips it still gets E9083, not prose.
#[test]
fn an_unknown_stream_language_is_its_code() {
    let streams = StreamChoice {
        audio: crate::job::StreamFilter::Langs(vec!["Klingonish".into()]),
        subtitles: crate::job::StreamFilter::All.into(),
    };
    let e = title_selection(&title(60.0), &streams, &NoopSink).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
    assert_code(&e, error::E_STREAM_LANGUAGE_UNKNOWN);
    assert_eq!(e.to_string(), "E9083: Klingonish");
}

// A relative target named like a libfreemkv code reads as E9084, not that code.
#[test]
fn an_existing_target_named_like_an_error_code_is_not_that_code() {
    let e = target_exists(Path::new("E7022 Movie.mkv"));
    assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
    assert_code(&e, error::E_REMUX_TARGET_EXISTS);
    assert_eq!(e.to_string(), "E9084: E7022 Movie.mkv");
}

#[test]
fn an_unopenable_image_leaves_nothing_behind() {
    let (_dir, target) = old_movie();
    let r = remux_iso(&job(target.clone(), true), &KeyParams::default(), &NoopSink);
    assert!(r.is_err());
    assert_eq!(read(&target), b"old");
    assert!(!partial_path(&target).exists());
}

#[test]
fn the_main_title_is_the_default_and_a_missing_title_is_range_error() {
    let mut disc = disc_of(vec![title(10.0), title(7200.0)]);
    assert_eq!(pick_title(&disc, None, &StreamFilter::All).unwrap(), 0);
    assert_eq!(pick_title(&disc, Some(1), &StreamFilter::All).unwrap(), 1);
    for index in [2, 5] {
        let e = pick_title(&disc, Some(index), &StreamFilter::All).unwrap_err();
        assert_code(&e, Error::DiscTitleRange { index, count: 2 }.code());
    }
    disc.titles.clear();
    for title in [None, Some(0)] {
        let e = pick_title(&disc, title, &StreamFilter::All).unwrap_err();
        assert_code(&e, error::E_NO_STREAMS);
    }
}

#[test]
fn plan_selection_defaults_to_every_stream() {
    let mut plan = MuxPlan::new(vec![0, 3]);
    let only = libfreemkv::StreamSelection {
        audio: libfreemkv::PidFilter::Only(vec![4352]),
        subtitle: libfreemkv::PidFilter::Only(vec![]),
    };
    plan.streams.push((3, only.clone()));
    assert!(plan.selection_for(0).is_all());
    assert_eq!(plan.selection_for(3), only);
}

// A remux's main title is title 0 unless the audio filter wants another cut's language,
// whether clips or cells prove the titles cuts of one programme; an explicit title always wins.
#[test]
fn a_remux_main_title_follows_the_audio_filter_among_cuts() {
    let cells = ["eng", "deu"].map(|language| audio_title(&[(7, 10)], language));
    for (case, titles) in [("clips", branch_titles()), ("cells", cells.to_vec())] {
        let disc = disc_of(titles);
        let pick = |title, audio| pick_title(&disc, title, &audio).unwrap();
        assert_eq!(pick(None, StreamFilter::All), 0, "{case}");
        for german in ["de", "deu"] {
            let german = || StreamFilter::Langs(vec![german.into()]);
            assert_eq!(pick(None, german()), 1, "{case}");
            assert_eq!(pick(Some(0), german()), 0, "{case}");
        }
    }
}

// A target that appears after the re-check is still the typed refusal (E9084) when
// publication finds it, and is never overwritten.
#[test]
fn a_target_appearing_before_publication_is_its_coded_refusal() {
    let (dir, target) = old_movie();
    let landing = dir.path().join("Movie.mkv.partial");
    std::fs::write(&landing, b"new").unwrap();
    let e = super::land(&landing, &job(target.clone(), false), &OsRemuxIo).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
    assert_code(&e, error::E_REMUX_TARGET_EXISTS);
    assert_eq!(read(&target), b"old");
}

// A Stop during the remux's own mux (incomplete, halted) is Halted, not a failure; an
// incomplete mux nobody stopped is E9078 naming the 1-based title. None of them replaces the
// target, and each is the title's verdict: TitleDone(Err), never Ok.
#[test]
fn a_remux_whose_mux_does_not_complete_keeps_the_target_and_reports_its_error() {
    for (case, end, shown) in [
        (
            "failed",
            failed as fn() -> io::Result<MuxOutcome>,
            "E6000: 12",
        ),
        ("incomplete", || Ok(outcome(false)), "E9078: 3"),
        ("stopped", halted, ""),
    ] {
        let (_dir, target) = old_movie();
        let sink = Events::default();
        let mux = |dest: &str| {
            std::fs::write(written_by(dest), whole())?;
            end()
        };
        let e = land(&job(target.clone(), true), 2, &title(600.0), &sink, mux).unwrap_err();
        match case {
            "stopped" => assert!(libfreemkv::is_halt(&e), "{e}"),
            _ => assert_eq!(e.to_string(), shown, "{case}"),
        }
        assert_eq!(read(&target), b"old", "{case}");
        assert!(!partial_path(&target).exists(), "{case}");
        let events = sink.0.into_inner().unwrap();
        let done = events.iter().filter(|e| e.starts_with("done:"));
        assert_eq!(done.collect::<Vec<_>>(), ["done:2:false"], "{case}");
    }
}

// Primitives whose no-replace publication is unsupported (a share that can neither hard-link
// nor rename without replacing); everything else is the OS's. The refusal wraps the OS error
// `errno` (libfreemkv's publish reports Linux's EINVAL from `RENAME_NOREPLACE` as `Unsupported`
// around it).
struct NoPublish(i32);
impl RemuxIo for NoPublish {
    fn publish(&self, _: &Path, _: &Path) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            io::Error::from_raw_os_error(self.0),
        ))
    }
    fn replace(&self, landing: &Path, target: &Path) -> io::Result<()> {
        self.publish(landing, target)
    }
}

// A remux of `bytes` to `target` that could not be published.
fn unpublished(target: &Path, bytes: Vec<u8>) -> io::Error {
    let mux = writes(bytes, true);
    land_through(&NoPublish(45), (target, false), &NoopSink, mux).unwrap_err()
}

fn kept_by(e: &io::Error) -> PathBuf {
    RemuxUnpublished::of(e).expect("kept").kept.clone()
}

// A kept output never replaces a file: an earlier kept copy (or a user's file) at
// `<target>.verified` stays, and the next is kept at the first free `<target>.verified.<n>`.
#[test]
fn an_unpublished_remux_never_overwrites_an_earlier_kept_output() {
    let (dir, target) = new_movie();
    let second = mkv(600.0, Some(599), 1);
    let kept = kept_by(&unpublished(&target, whole()));
    assert_eq!(kept, verified_path(&target));
    let again = kept_by(&unpublished(&target, second.clone()));
    assert_eq!(again, dir.path().join("Movie.mkv.verified.1"));
    assert_eq!(read(&kept), whole(), "the earlier copy stays");
    assert_eq!(read(&again), second);
}

// A target name too long for `<target>.verified` (255 bytes with `.partial`, 256 with
// `.verified`) keeps the output under a short name beside it, never at `<target>.partial`,
// which the next remux to the target sweeps first.
#[test]
fn a_kept_output_whose_name_does_not_fit_is_kept_outside_the_partial() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join(format!("{}.mkv", "m".repeat(243)));
    assert_eq!(partial_path(&target).file_name().unwrap().len(), 255);
    let kept = kept_by(&unpublished(&target, whole()));
    assert_ne!(kept, partial_path(&target));
    assert_eq!(kept.parent(), target.parent());
    assert_eq!(read(&kept), whole());
    // The next remux to the target sweeps its stale partial, never the kept output.
    let _ = unpublished(&target, b"not an mkv".to_vec());
    assert_eq!(read(&kept), whole());
}

// OS primitives whose `keep` first runs `during` once (another writer, or another remux
// keeping meanwhile), then moves as production does, or fails when `fails`.
struct KeepRace<'a> {
    during: &'a (dyn Fn(&Path) + Sync),
    ran: AtomicBool,
    fails: bool,
}
impl<'a> KeepRace<'a> {
    fn new(during: &'a (dyn Fn(&Path) + Sync), fails: bool) -> Self {
        let ran = AtomicBool::new(false);
        KeepRace { during, ran, fails }
    }
}
impl RemuxIo for KeepRace<'_> {
    fn keep(&self, landing: &Path, name: &Path) -> io::Result<()> {
        if !self.ran.swap(true, Ordering::SeqCst) {
            (self.during)(name);
        }
        match self.fails {
            true => Err(io::Error::other("rename failed")),
            false => std::fs::rename(landing, name),
        }
    }
}

// Two remuxes to different long-named targets in one folder (each holding only its own
// target's lock) both fall back to the shared short names: they never keep to the same one.
#[test]
fn concurrent_keeps_to_different_targets_never_share_a_name() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let (ta, tb) = (at(&"a".repeat(250)), at(&"b".repeat(250)));
    let (la, lb) = (at("a.landing"), at("b.landing"));
    std::fs::write(&la, b"title A").unwrap();
    std::fs::write(&lb, b"title B").unwrap();
    let b_kept = Mutex::new(None);
    let b_keeps = |_: &Path| {
        *b_kept.lock().unwrap() = keep_unpublished(&lb, &tb, &NoopSink, &OsRemuxIo);
    };
    let rio = KeepRace::new(&b_keeps, false);
    let a_kept = keep_unpublished(&la, &ta, &NoopSink, &rio).expect("A kept");
    let b_kept = b_kept.lock().unwrap().clone().expect("B kept");
    assert_ne!(a_kept, b_kept);
    assert_eq!(read(&a_kept), b"title A");
    assert_eq!(read(&b_kept), b"title B");
}

// A writer that creates a kept name (exclusively) while the keep runs never has its file
// replaced: the name is reserved before the output moves there.
#[test]
fn a_kept_name_created_during_the_keep_is_never_replaced() {
    let (_dir, target, landing) = verified_landing();
    let created = AtomicBool::new(false);
    let foreign = |name: &Path| {
        let f = std::fs::File::create_new(name);
        if f.and_then(|mut f| f.write_all(b"foreign")).is_ok() {
            created.store(true, Ordering::SeqCst);
        }
    };
    let rio = KeepRace::new(&foreign, false);
    let kept = keep_unpublished(&landing, &target, &NoopSink, &rio).expect("kept");
    assert_eq!(read(&kept), b"verified");
    let intact = std::fs::read(verified_path(&target)).is_ok_and(|b| b == b"foreign");
    assert!(
        !created.load(Ordering::SeqCst) || intact,
        "the foreign file stays"
    );
}

// A verified remux at its `.partial`, and the target it could not be published to.
fn verified_landing() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let (dir, target) = new_movie();
    let landing = partial_path(&target);
    std::fs::write(&landing, b"verified").unwrap();
    (dir, target, landing)
}

// Every keep through `rio` fails and the output stays. Returns the file then at the first kept
// name, and how many of the other names still hold one.
fn failed_keep(rio: &dyn RemuxIo) -> (Vec<u8>, usize) {
    let (_dir, target, landing) = verified_landing();
    assert_eq!(keep_unpublished(&landing, &target, &NoopSink, rio), None);
    assert_eq!(read(&landing), b"verified");
    let first = std::fs::read(verified_path(&target)).expect("the first kept name stays");
    let others = kept_names(&target).skip(1).filter(|n| n.exists());
    (first, others.count())
}

// A move that fails never removes an empty file another writer renamed over the placeholder:
// it is not the file the keep created.
#[test]
fn a_failed_keep_leaves_a_foreign_empty_file_at_its_name() {
    let dir = tempfile::tempdir().unwrap();
    let swap = |name: &Path| {
        let other = dir.path().join("other");
        std::fs::write(&other, b"").unwrap();
        std::fs::rename(&other, name).unwrap();
    };
    assert_eq!(failed_keep(&KeepRace::new(&swap, true)), (vec![], 0));
}

// A move that fails never removes its own placeholder once another writer wrote into it:
// it is no longer the empty file the keep created.
#[test]
fn a_failed_keep_leaves_its_placeholder_once_written_into() {
    let write_in = |name: &Path| {
        let mut f = std::fs::OpenOptions::new().write(true).open(name).unwrap();
        f.write_all(b"written in place").unwrap();
    };
    let rio = KeepRace::new(&write_in, true);
    assert_eq!(failed_keep(&rio), (b"written in place".to_vec(), 0));
}

// A symlink left at the kept name, pointing at our moved-aside empty placeholder, is never
// removed: the check does not follow it.
#[cfg(unix)]
#[test]
fn a_failed_keep_leaves_a_symlink_to_its_placeholder() {
    let dir = tempfile::tempdir().unwrap();
    let link = |name: &Path| {
        let aside = dir.path().join("aside");
        std::fs::rename(name, &aside).unwrap();
        std::os::unix::fs::symlink(&aside, name).unwrap();
    };
    assert_eq!(failed_keep(&KeepRace::new(&link, true)), (vec![], 0));
}

// A placeholder whose identity could not be read is never removed: nothing proves it is ours.
#[test]
fn a_failed_keep_leaves_a_placeholder_with_no_readable_identity() {
    let rio = BlindKeep(KeepRace::new(&|_| {}, true));
    assert_eq!(failed_keep(&rio), (vec![], 2 * KEPT_NAMES - 1));
}

// OS primitives as `KeepRace`, but the identity of a file can never be read.
struct BlindKeep<'a>(KeepRace<'a>);
impl RemuxIo for BlindKeep<'_> {
    fn keep(&self, landing: &Path, name: &Path) -> io::Result<()> {
        self.0.keep(landing, name)
    }
    fn file_id(&self, _: &Path) -> Option<(u64, u64)> {
        None
    }
}

// Every kept name taken: the remux fails E5000 (kind Unsupported) with no `RemuxUnpublished`,
// its partial is removed, and every file at a kept name is left as it was.
#[test]
fn an_unpublished_remux_with_every_kept_name_taken_keeps_nothing() {
    let (_dir, target) = new_movie();
    let names: Vec<PathBuf> = kept_names(&target).collect();
    assert_eq!(names.len(), 2 * KEPT_NAMES);
    for name in &names {
        std::fs::write(name, b"taken").unwrap();
    }
    assert_unpublished_and_not_kept(&unpublished(&target, whole()));
    assert!(!partial_path(&target).exists() && !target.exists());
    for name in &names {
        assert_eq!(read(name), b"taken", "{}", name.display());
    }
}

#[track_caller]
fn assert_unpublished_and_not_kept(e: &io::Error) {
    assert_eq!(e.kind(), io::ErrorKind::Unsupported, "{e}");
    assert_code(e, error::E_IO_ERROR);
    assert!(RemuxUnpublished::of(e).is_none());
}

// A kept output's error shows the coded I/O text once: it is not also a source in the chain.
#[test]
fn an_unpublished_remux_error_shows_its_text_once_in_the_chain() {
    let (_dir, target) = new_movie();
    let e = unpublished(&target, whole());
    let mut chain = vec![e.to_string()];
    let mut next = std::error::Error::source(&e);
    while let Some(cause) = next {
        chain.push(cause.to_string());
        next = cause.source();
    }
    assert!(chain[0].starts_with("E5000"), "{chain:?}");
    let coded = chain.iter().filter(|text| text.starts_with("E5000"));
    assert_eq!(coded.count(), 1, "{chain:?}");
}

// A target filesystem that cannot publish without replacing fails the remux with a coded
// error naming the verified output it keeps as `<target>.verified` (never a `.partial`, which
// a retry sweeps): a retry that fails again leaves it. The target is not created. EINVAL is
// what Linux answers for no RENAME_NOREPLACE, on NFS or a FUSE share.
#[test]
fn an_unsupported_no_replace_publish_keeps_the_verified_output() {
    for errno in [45, 22] {
        let (dir, target) = new_movie();
        let to = (&*target, false);
        let (rio, sink) = (NoPublish(errno), Events::default());
        let e = land_through(&rio, to, &sink, writes(whole(), true)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Unsupported, "{e}");
        assert_code(&e, error::E_IO_ERROR);
        let kept = verified_path(&target);
        assert_eq!(kept_by(&e), kept);
        assert!(!target.exists(), "nothing published");
        assert_eq!(read(&kept), whole());
        assert!(!partial_path(&target).exists());
        let lock = dir.path().join("Movie.mkv.lock");
        assert!(!lock.exists(), "the lock is released");
        // A retry whose mux fails sweeps its own partial, never the kept copy.
        let retried = land_through(&rio, to, &sink, |dest| {
            std::fs::write(written_by(dest), b"half")?;
            failed()
        });
        assert!(retried.is_err());
        assert_eq!(read(&kept), whole(), "retry");
    }
}

// With `replace` the publication is a plain rename: its failure is coded (E5000, its own
// kind) and keeps nothing.
#[test]
fn a_failed_replacing_rename_is_coded_and_keeps_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("missing-folder").join("Movie.mkv");
    let landing = dir.path().join("Movie.mkv.partial");
    std::fs::write(&landing, b"new").unwrap();
    let e = super::land(&landing, &job(target, true), &OsRemuxIo).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}");
    assert_code(&e, error::E_IO_ERROR);
    assert!(RemuxUnpublished::of(&e).is_none());
}

// A replacing remux whose rename fails Unsupported is a plain coded failure: no kept output,
// no `RemuxUnpublished`; its partial is removed and the existing target is untouched.
#[test]
fn an_unsupported_replacing_rename_keeps_nothing() {
    let (_dir, target) = old_movie();
    let mux = writes(whole(), true);
    let e = land_through(&NoPublish(45), (&target, true), &NoopSink, mux).unwrap_err();
    assert_unpublished_and_not_kept(&e);
    assert!(!verified_path(&target).exists() && !partial_path(&target).exists());
    assert_eq!(read(&target), b"old");
}

// The image `iso` as two aliased cuts, title 0 English and title 1 German (still muxing its
// own clip, K2): both carry the segments the scan found for title 0.
fn branch_disc(iso: &Path) -> libfreemkv::Disc {
    let (mut disc, _) = libfreemkv::scan_iso(iso, Default::default()).unwrap();
    let shared = disc.titles[0].selection_evidence.segments.clone();
    assert!(!shared.is_empty(), "the scan describes title 0 by segments");
    for (title, language) in disc.titles.iter_mut().zip(["eng", "deu"]) {
        title.selection_evidence.segments = shared.clone();
        for stream in &mut title.streams {
            if let libfreemkv::Stream::Audio(a) = stream {
                a.language = language.into();
            }
        }
    }
    disc
}

// A remux with no title picks the main title by the job's audio, and keys exactly that
// title: a Known set covering only the German cut remuxes it (no E7022 for title 0), and
// key sources are asked once, for the picked title alone (no second resolve).
#[test]
fn a_remux_keys_the_audio_picked_cut_alone() {
    let fx = bd_image(&[Some(K1), Some(K2)], 2);
    let dir = tempfile::tempdir().unwrap();
    let iso = fx.write(dir.path(), "d.iso");
    assert_eq!(
        pick_title(&branch_disc(&iso), None, &StreamFilter::All).unwrap(),
        0
    );
    let remux = |name: &str, opts: OpenImageOptions| {
        let job = RemuxJob {
            iso: ImageSource::Iso(iso.clone()),
            streams: language("de"),
            ..job(dir.path().join(name), false)
        };
        let opts = OpenImageOptions {
            disc: Some(branch_disc(&iso)),
            ..opts
        };
        let sink = Events::default();
        let report = remux_opening(&job, opts, &sink, &Halt::new()).expect("remuxes");
        assert!(report.outcome.completed);
        assert!(sink.0.lock().unwrap().contains(&"start:1".to_string()));
    };
    let only_de = keys_of(&fx, vec![1], &[K2]);
    remux("known.mkv", OpenImageOptions::known(only_de));
    // Resolving from sources: one request, and for title 1 alone (only its key K2 is held,
    // so a resolve over title 0 would be refused).
    let calls = Calls::default();
    let f = factory(&[(Answer::Online, &[K2])], &calls);
    remux("resolved.mkv", OpenImageOptions::resolve(f));
    assert_eq!(calls.len(), 1, "for title 1: {:?}", calls.all());
}

fn language(name: &str) -> StreamChoice {
    StreamChoice {
        audio: StreamFilter::Langs(vec![name.into()]),
        ..StreamChoice::default()
    }
}

// Only a file sink's path is ever removed after a failed title: a network or stdio sink
// names no file (`network://host:port` must never become `remove_file("host:port")`), and a
// folder sink is left alone.
#[test]
fn only_a_file_sink_names_an_output_file() {
    for dest in [
        "mkv:///o/a.mkv",
        "m2ts:///o/a.m2ts",
        "mp4:///o/a.mp4",
        "mpg:///o/a.mpg",
        "fvi:///o/a.fvi",
        "chapters:///o/a.xml",
        "json:///o/a.json",
    ] {
        let path = dest.split_once("://").unwrap().1;
        assert_eq!(output_file(dest), Some(PathBuf::from(path)), "{dest}");
    }
    for dest in [
        "network://127.0.0.1:9000",
        "stdio://",
        "null://",
        "mkv:///o/dir/",
    ] {
        assert_eq!(output_file(dest), None, "{dest}");
    }
}

// A real mux of an image title reports its output opening, with the identity of the file it
// opened, to the title's `OpenedWatch`: the evidence a failed title uses to remove its file.
#[test]
fn a_real_mux_reports_its_output_opening_to_the_watch() {
    let dir = tempfile::tempdir().unwrap();
    let (opened, _) = opened_image(dir.path());
    let out = dir.path().join("t.mkv");
    let dest = url(&out);
    let watch = OpenedWatch::new(&dest);
    let note = |e: &Event<'_>| watch.note(e);
    let sink = Tap {
        event: Some(&note),
        ..Tap::over(&NoopSink)
    };
    assert!(watch.opened.get().is_none());
    let selection = libfreemkv::StreamSelection::default();
    let mux = mux_options(false);
    let r = mux_opened_title(&opened, &opened.keys, 0, selection, &dest, &mux, &sink);
    assert!(r.unwrap().completed);
    let file = file_id(&out);
    assert!(file.is_some());
    assert_eq!(watch.opened.get(), Some(&file), "OutputOpened reached it");
}

// The production title closure hands the real mux the title's watch, not the outer sink: a
// real mux that opened its output and then failed (an Err, no outcome) leaves nothing there.
#[test]
fn a_real_mux_failing_after_its_open_removes_its_output() {
    let dir = tempfile::tempdir().unwrap();
    let (opened, _) = opened_image(dir.path());
    let out = dir.path().join("t0.mkv");
    let (plan, dest) = (MuxPlan::new(vec![0]), |_: usize| url(&out));
    let fail_after_open = |muxed: io::Result<MuxOutcome>| {
        assert!(muxed?.output_opened, "the real mux opened its output");
        failed()
    };
    let token = Halt::new();
    let r = mux_image_titles_then(&opened, &plan, &dest, &NoopSink, &token, fail_after_open);
    assert_failed(&r);
    assert!(!out.exists(), "the failed title's output is removed");
}

#[test]
fn activity_reports_only_real_growth_spaced_apart_unless_last() {
    let mut a = Activity::new(Duration::from_secs(3600));
    assert!(!a.due(0, false), "no growth is no progress");
    assert!(a.due(10, false), "the first growth reports at once");
    assert!(!a.due(20, false), "too soon after the last report");
    assert!(a.due(20, true), "the last one is always reported");
    assert!(!a.due(20, true), "no growth, nothing to report");
}

#[test]
fn lock_beat_refreshes_the_mtime_at_most_once_per_interval() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f");
    std::fs::write(&path, b"x").unwrap();
    let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    let old = std::time::UNIX_EPOCH + Duration::from_secs(1_000);
    file.set_modified(old).unwrap();
    let (touch, every) = (OsRemuxIo.toucher(), Duration::from_secs(3600));
    let mut beat = LockBeat::new(file.try_clone().ok(), every, touch);
    beat.progressed();
    // The beat may land after `progressed` returns.
    let t0 = Instant::now();
    let mtime = || std::fs::metadata(&path).unwrap().modified().unwrap();
    while mtime() <= old && t0.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(mtime() > old, "the first beat refreshes");
    file.set_modified(old).unwrap();
    beat.progressed();
    drop(beat);
    std::thread::sleep(Duration::from_millis(50));
    let second = std::fs::metadata(&path).unwrap().modified().unwrap();
    assert_eq!(
        second, old,
        "a second beat inside the interval does nothing"
    );
}

#[test]
fn the_final_sync_step_is_always_reported() {
    struct TwoSteps;
    impl RemuxIo for TwoSteps {
        fn sync(
            &self,
            _f: &std::fs::File,
            _h: &Halt,
            on: &mut dyn FnMut(u64, u64),
        ) -> io::Result<()> {
            on(5, 10);
            on(10, 10);
            Ok(())
        }
    }
    #[derive(Default)]
    struct Done(Mutex<Vec<u64>>);
    impl Sink for Done {
        fn progress(&self, p: &crate::sink::Progress) {
            self.0.lock().unwrap().push(p.bytes_done);
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p");
    std::fs::write(&path, b"x").unwrap();
    let timing = RemuxTiming {
        activity_every: Duration::from_secs(3600),
        lock_beat: Duration::from_secs(3600),
        ..RemuxTiming::default()
    };
    let sink = Done::default();
    let halt = EngineHalt::new(&Halt::new(), None);
    durable_sync(&TwoSteps, &path, &halt, &sink, timing).unwrap();
    assert_eq!(*sink.0.lock().unwrap(), [5, 10]);
}

#[test]
fn a_stale_partial_is_removed_and_a_missing_one_is_fine() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.mkv.partial");
    std::fs::write(&path, b"x").unwrap();
    remove_stale_partial(&path).unwrap();
    assert!(!path.exists());
    remove_stale_partial(&path).unwrap();
    let as_dir = dir.path().join("d");
    std::fs::create_dir(&as_dir).unwrap();
    assert!(remove_stale_partial(&as_dir).is_err());
}

#[test]
fn a_partial_file_guard_removes_its_file_unless_disarmed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.partial");
    std::fs::write(&path, b"x").unwrap();
    let guard = || Cleanup {
        partial: Some(path.clone()),
        lock: None,
        remove: OsRemuxIo.remover(),
        wait: Duration::from_secs(5),
    };
    drop(guard());
    assert!(!path.exists());
    std::fs::write(&path, b"x").unwrap();
    let mut guard = guard();
    guard.partial = None;
    drop(guard);
    assert!(path.exists());
}

#[test]
fn a_replacing_publish_that_hits_an_existing_name_is_a_plain_io_error() {
    struct Racy;
    impl RemuxIo for Racy {
        fn replace(&self, _landing: &Path, _target: &Path) -> io::Result<()> {
            Err(io::ErrorKind::AlreadyExists.into())
        }
        fn publish(&self, _landing: &Path, _target: &Path) -> io::Result<()> {
            Err(io::ErrorKind::AlreadyExists.into())
        }
    }
    let target = PathBuf::from("/nowhere/Movie.mkv");
    let landing = partial_path(&target);
    let replacing = super::land(&landing, &job(target.clone(), true), &Racy).unwrap_err();
    assert_eq!(replacing.kind(), io::ErrorKind::AlreadyExists);
    assert!(!replacing.to_string().starts_with("E9084"), "{replacing}");
    let publishing = super::land(&landing, &job(target, false), &Racy).unwrap_err();
    assert!(publishing.to_string().starts_with("E9084"), "{publishing}");
}

#[test]
fn a_refusal_with_no_planned_title_starts_no_title() {
    for (titles, index, events) in [
        (vec![], None, &[][..]),
        (vec![3], Some(3), &["start:3", "done:3:false", "failed:3"]),
    ] {
        let sink = Events::default();
        let dest = |i: usize| format!("t{i}.mkv");

        let out = refused_up_front(Error::NoStreams, &MuxPlan::new(titles), &dest, &sink);
        let RipOutcome::Failed { title_index, .. } = out else {
            panic!("{out:?}")
        };
        assert!(index.is_none_or(|i| i == title_index), "{title_index}");
        assert_eq!(*sink.0.lock().unwrap(), events);
    }
}

// The job's default audio language, as the user typed it, decides which track of the MKV is
// the default one; without it the disc's first track stays the default.
#[test]
fn a_remux_marks_the_asked_audio_language_default() {
    for (asked, german) in [(None, false), (Some("German"), true)] {
        let (flags, _) = bilingual_remux(StreamChoice::default(), asked);
        let want = [("eng".to_string(), !german), ("deu".to_string(), german)];
        assert_eq!(flags, want, "asked for {asked:?}");
    }
}

// A remux of a title with English and German audio: each track's language and default flag,
// and what was said.
fn bilingual_remux(streams: StreamChoice, default: Option<&str>) -> (Vec<(String, bool)>, Said) {
    let mut fx = bd_image(&[Some(K1)], 1);
    let dir = tempfile::tempdir().unwrap();
    let iso = fx.write(dir.path(), "d.iso");
    let keys = keys_of(&fx, vec![0], &[K1]);
    crate::test_fixtures::add_german_audio(&mut fx.disc.titles[0]);
    let opts = OpenImageOptions {
        disc: Some(fx.disc),
        ..OpenImageOptions::known(keys)
    };
    let target = dir.path().join("o.mkv");
    let job = RemuxJob {
        iso: ImageSource::Iso(iso),
        title: Some(0),
        streams,
        default_audio_language: default.map(str::to_string),
        ..job(target.clone(), false)
    };
    let said = Said::default();
    remux_opening(&job, opts, &said, &Halt::new()).expect("remuxes");
    (default_flags(&target), said)
}

// A Sink keeping its log lines.
#[derive(Default)]
struct Said(Mutex<Vec<(Level, String)>>);
impl Sink for Said {
    fn log(&self, level: Level, msg: &str) {
        self.0.lock().unwrap().push((level, msg.to_string()));
    }
}
impl Said {
    // How many lines at `level` hold every one of `texts`.
    fn count(&self, level: Level, texts: &[&str]) -> usize {
        let lines = self.0.lock().unwrap();
        let holds = |l: &&(Level, String)| l.0 == level && texts.iter().all(|t| l.1.contains(t));
        lines.iter().filter(holds).count()
    }
    #[track_caller]
    fn assert_warned(&self, texts: &[&str]) {
        let n = self.count(Level::Warn, texts);
        assert!(n > 0, "no {texts:?} in {:?}", self.0.lock().unwrap());
    }
}
// Remux `job` over its image, keyed from a keydb holding K1 and K2.
fn keyed_remux(job: &RemuxJob, sink: &dyn Sink) -> io::Result<RemuxReport> {
    let f = factory(&[(Answer::Keydb, &[K1, K2])], &Calls::default());
    remux_opening(job, OpenImageOptions::resolve(f), sink, &Halt::new())
}

// A landing removes or replaces its target and `.partial`: neither may be the image being
// read, nor a folder source's own stream file.
#[test]
fn a_remux_never_lands_on_its_own_image() {
    let fx = bd_image(&[Some(K1)], 1);
    for case in ["the target", "its partial", "a folder's clip"] {
        let (dir, mut target) = new_movie();
        let (source, own) = match case {
            "a folder's clip" => {
                let folder = dir.path().join("disc");
                target = fx.write_folder(&folder);
                (ImageSource::Dir(folder), target.clone())
            }
            "the target" => {
                let iso = fx.write(dir.path(), "Movie.mkv");
                (ImageSource::Iso(iso.clone()), iso)
            }
            _ => {
                let iso = fx.write(dir.path(), "Movie.mkv.partial");
                (ImageSource::Iso(iso.clone()), iso)
            }
        };
        let before = read(&own);
        let j = RemuxJob {
            iso: source,
            ..job(target, true)
        };
        let e = keyed_remux(&j, &NoopSink).map(drop).expect_err(case);
        assert_code(&e, Error::RemuxStagingInvalid.code());
        assert!(read(&own) == before, "{case}");
    }
}

// A title sink that is the image itself is refused before the mux would truncate it.
#[test]
fn an_image_title_is_never_muxed_over_its_image() {
    let dir = tempfile::tempdir().unwrap();
    let (opened, iso) = opened_image(dir.path());
    let before = read(&iso);
    let r = mux_image(&opened, &iso, &NoopSink);
    let refused = error::E_STREAM_URL_INVALID;
    assert!(
        matches!(r, RipOutcome::Failed { code: Some(c), .. } if c == refused),
        "{r:?}"
    );
    assert!(read(&iso) == before);
}

// A remux of a title the image does not hold in full is refused (E6022) and the old target
// kept: judged by the mapfile the image was opened with, whatever becomes of it since.
#[test]
fn a_remux_of_a_title_with_unread_sectors_is_refused() {
    let gone: fn(&Path) = |sidecar| std::fs::remove_file(sidecar).unwrap();
    for (case, title, scoped, after_open) in [
        ("the staging lacks it", 1, true, None),
        ("a stopped copy never read it", 0, false, None),
        (
            "the mapfile breaks",
            0,
            false,
            Some(break_sidecar as fn(&Path)),
        ),
        ("the mapfile goes", 0, false, Some(gone)),
    ] {
        let fx = bd_image(&[Some(K1), Some(K2)], 2);
        let (dir, target) = old_movie();
        let iso = fx.write(dir.path(), "d.iso");
        let sidecar = crate::mapfile_path_for(&iso);
        let total = fx.img.image.len() as u64;
        let mut map = crate::Mapfile::create(&sidecar, total, "t").unwrap();
        map.record(0, total, SectorStatus::Finished).unwrap();
        let (s, n) = fx.clip(0);
        let pos = u64::from(s) * 2048;
        match scoped {
            true => map.set_scope(vec![(pos, u64::from(n) * 2048)]),
            false => map
                .record(pos + 3 * 2048, 2048, SectorStatus::NonTried)
                .unwrap(),
        }
        map.set_disc_hash(&fx.disc.aacs.as_ref().unwrap().disc_hash);
        map.flush().unwrap();
        let j = RemuxJob {
            iso: ImageSource::Iso(iso),
            title: Some(title),
            ..job(target.clone(), true)
        };
        if let Some(change) = after_open {
            after_scan(sidecar, change);
        }
        let r = keyed_remux(&j, &NoopSink);
        scan_hook::clear();
        let e = r.map(drop).expect_err(case);
        let path = String::new();
        assert_code(&e, Error::ImageScoped { path }.code());
        assert_eq!(read(&target), b"old", "{case}");
    }
}

// Runs `change` on the sidecar at `path` once this thread's image scan is done.
fn after_scan(path: PathBuf, change: fn(&Path)) {
    scan_hook::set(move |at| {
        if at == scan_hook::At::Done {
            change(&path);
        }
    });
}

fn break_sidecar(path: &Path) {
    std::fs::write(path, "not a mapfile\n").unwrap();
}

#[test]
fn a_remux_says_when_it_could_not_check_for_unread_sectors() {
    let fx = bd_image(&[Some(K1)], 1);
    let (dir, target) = new_movie();
    let iso = fx.write(dir.path(), "d.iso");
    after_scan(crate::mapfile_path_for(&iso), break_sidecar);
    let j = RemuxJob {
        iso: ImageSource::Iso(iso),
        title: Some(0),
        ..job(target, true)
    };
    let said = Said::default();
    let r = keyed_remux(&j, &said);
    scan_hook::clear();
    r.expect("remuxes");
    said.assert_warned(&["mapfile cannot be read"]);
}

// Nobody watches a remux: a language the title lacks must not drop its audio.
#[test]
fn a_remux_for_an_absent_language_keeps_the_audio() {
    let fx = bd_image(&[Some(K1)], 1);
    let (dir, target) = old_movie();
    let j = RemuxJob {
        iso: ImageSource::Iso(fx.write(dir.path(), "d.iso")),
        streams: language("jpn"),
        ..job(target.clone(), true)
    };
    let said = Said::default();
    keyed_remux(&j, &said).expect("remuxes");
    assert_eq!(default_flags(&target), [("eng".to_string(), true)]);
    assert_eq!(said.count(Level::Warn, &["jpn"]), 1, "{:?}", said.0);
}

// A raw mux asks no key source: a clear clip is muxed, and ciphertext fails for having no
// frames, never for a missing key.
#[test]
fn a_raw_image_mux_asks_for_no_key() {
    let no_frames = RipOutcome::Failed {
        title_index: 0,
        code: Some(error::E_MKV_INVALID),
        kind: io::ErrorKind::InvalidData,
        data: String::new(),
    };
    let written = RipOutcome::Ok { titles_written: 1 };
    for (clip, want) in [(None, written), (Some(K1), no_frames)] {
        let fx = bd_image(&[clip], 1);
        let dir = tempfile::tempdir().unwrap();
        let source = ImageSource::Iso(fx.write(dir.path(), "d.iso"));
        let calls = Calls::default();
        let opts = OpenImageOptions {
            scope: Some(KeyScope::None),
            ..OpenImageOptions::resolve(factory(&[(Answer::Keydb, &[])], &calls))
        };
        let opened = crate::open_image_with(&source, opts).unwrap();
        let plan = MuxPlan {
            mux: mux_options(true),
            ..MuxPlan::new(vec![0])
        };
        let out = dir.path().join("t.mkv");
        let r = mux_image_titles(&opened, &plan, &|_| url(&out), &NoopSink);
        assert_eq!(calls.len(), 0, "{:?}", calls.all());
        assert_eq!(r, want);
        if clip.is_some() {
            assert!(!out.exists(), "a failed title keeps no file");
        } else {
            assert!(std::fs::metadata(&out).unwrap().len() > 0);
        }
    }
}

// A failed title whose file stays under its final name, or cannot even be looked at, is named,
// so it is not taken as whole.
#[cfg(unix)]
#[test]
fn a_failed_titles_file_that_may_be_left_is_named() {
    use std::os::unix::fs::PermissionsExt;
    for (folder_mode, says) in [(0o555, ""), (0o000, "could not be checked")] {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("out");
        std::fs::create_dir(&folder).unwrap();
        let mode = |mode| {
            let permissions = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(&folder, permissions).unwrap();
        };
        mode(0o555);
        let root = std::fs::File::create(folder.join("probe")).is_ok();
        mode(0o755);
        if root {
            return;
        }
        let out = folder.join("t0.mkv");
        let said = Said::default();
        let r = mux_one(&out, &said, |dest, sink| {
            half_a_title(dest, sink);
            mode(folder_mode);
            failed()
        });
        mode(0o755);
        assert_failed(&r);
        said.assert_warned(&[says, &out.display().to_string()]);
    }
}

// The remux writes the streams its job asks for, and every one with no choice.
#[test]
fn a_remux_keeps_only_the_streams_asked_for() {
    for (streams, want) in [
        (language("eng"), &["eng"][..]),
        (StreamChoice::default(), &["eng", "deu"]),
    ] {
        let (flags, _) = bilingual_remux(streams, None);
        let tracks: Vec<String> = flags.into_iter().map(|t| t.0).collect();
        assert_eq!(tracks, want);
    }
}

// Primitives that publish by hard link where the unlink of the landing then fails, as on a
// share without a no-replace rename: the landing stays under its own name.
struct LinkIo;
impl RemuxIo for LinkIo {
    fn publish(&self, landing: &Path, target: &Path) -> io::Result<()> {
        std::fs::hard_link(landing, target)
    }
}

#[test]
fn a_landing_left_by_a_linking_publish_is_removed() {
    let (_dir, target) = new_movie();
    let mux = writes(whole(), true);
    land_through(&LinkIo, (&target, false), &NoopSink, mux).expect("published");
    assert_eq!(read(&target), whole());
    assert!(!partial_path(&target).exists());
}

// The target may appear while a remux waits for the lock: refused before the mux.
#[test]
fn a_target_that_appeared_during_the_lock_wait_is_refused_before_the_mux() {
    let (_dir, target) = old_movie();
    let mut muxed = false;
    let e = land_through(&OsRemuxIo, (&target, false), &NoopSink, |dest| {
        muxed = true;
        writes(whole(), true)(dest)
    })
    .unwrap_err();
    assert_code(&e, error::E_REMUX_TARGET_EXISTS);
    assert!(!muxed, "the title was muxed before the refusal");
    assert_eq!(read(&target), b"old");
    assert!(!partial_path(&target).exists());
    assert!(!libfreemkv::io::artifact_lock::lock_path(&target).exists());
}

// A Stop that lands once the last title's mux has opened its output: the real mux returns
// incomplete, which is a halted rip with no file kept, never a written title.
#[test]
fn a_stop_during_the_last_title_is_halted_not_written() {
    // Raises the Stop as the output opens, then holds the mux until the watcher passed it on.
    struct StopOnOpen(Arc<AtomicBool>, Halt);
    impl libfreemkv::Events for StopOnOpen {
        fn event(&self, e: &libfreemkv::Event<'_>) {
            if matches!(e, libfreemkv::Event::OutputOpened { .. }) {
                self.0.store(true, Ordering::SeqCst);
                let t0 = Instant::now();
                while !self.1.is_cancelled() && t0.elapsed() < Duration::from_secs(10) {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
        }
    }
    struct Stoppable(Arc<AtomicBool>);
    impl Sink for Stoppable {
        fn should_cancel(&self) -> bool {
            self.0.load(Ordering::SeqCst)
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let (opened, iso) = opened_image(dir.path());
    let stop = Arc::new(AtomicBool::new(false));
    let out = dir.path().join("t0.mkv");
    let r = mux_one(&out, &Stoppable(stop.clone()), |dest, watch| {
        let mux_halt = Halt::new();
        let extra = Arc::new(StopOnOpen(stop.clone(), mux_halt.clone()));
        let title = libfreemkv::ScannedTitle::of(&opened.disc, 0).unwrap();
        let source = libfreemkv::Source::from_image(&iso, title);
        let opts = mux_options(false);
        crate::mux::with_mux_watcher_for(
            watch,
            dest,
            Some(mux_halt),
            false,
            Some(extra),
            |ctx| -> io::Result<MuxOutcome> {
                let muxed =
                    libfreemkv::mux_with_keys(source, Some(&opened.keys), dest, &opts, ctx)?;
                assert!(muxed.output_opened && !muxed.completed, "{muxed:?}");
                Ok(muxed)
            },
        )
    });
    assert!(stop.load(Ordering::SeqCst), "the output was opened");
    assert_eq!(r, RipOutcome::Halted);
    assert!(!out.exists(), "no truncated file is kept");
}

// A remux that lost data still replaces its target, but says so while the old file is there.
#[test]
fn a_lossy_remux_is_announced_before_it_replaces_the_target() {
    struct AtWarn(PathBuf, Mutex<Vec<(String, Vec<u8>)>>);
    impl Sink for AtWarn {
        fn log(&self, level: Level, msg: &str) {
            if level == Level::Warn {
                let held = read(&self.0);
                self.1.lock().unwrap().push((msg.to_string(), held));
            }
        }
    }
    let clean = outcome(true);
    let lossy = MuxOutcome {
        errors: 2,
        lost_bytes: 12288,
        ..outcome(true)
    };
    let dropped = MuxOutcome {
        undelivered_streams: vec![1],
        ..outcome(true)
    };
    for (muxed, warns) in [(clean, 0), (lossy, 1), (dropped, 1)] {
        let (_dir, target) = old_movie();
        let sink = AtWarn(target.clone(), Mutex::default());
        let r = land_through(&OsRemuxIo, (&target, true), &sink, |dest| {
            std::fs::write(written_by(dest), whole())?;
            Ok(muxed)
        })
        .unwrap();
        assert!(r.replaced);
        let said = sink.1.lock().unwrap();
        let loss: Vec<_> = said.iter().filter(|l| l.0.contains("not whole")).collect();
        assert_eq!(loss.len(), warns, "{said:?}");
        let name = target.display().to_string();
        assert!(loss.iter().all(|l| l.0.contains(&name) && l.1 == b"old"));
    }
}

// Primitives whose no-replace publication fails with libfreemkv's `Fault`.
struct FaultyPublish(libfreemkv::io::publish::Fault);
impl RemuxIo for FaultyPublish {
    fn publish(&self, _: &Path, _: &Path) -> io::Result<()> {
        Err(io::Error::other(self.0))
    }
}

// A publication that may have left a file at the target says so, naming it.
#[test]
fn a_publish_fault_names_what_it_may_have_left() {
    use libfreemkv::io::publish::Fault;
    for (fault, says) in [
        (Fault::ClaimLeft, "empty file"),
        (Fault::SizeMismatch, "may already be there"),
    ] {
        let (_dir, target) = new_movie();
        let (rio, said) = (FaultyPublish(fault), Said::default());
        let e = land_through(&rio, (&target, false), &said, writes(whole(), true)).unwrap_err();
        assert_code(&e, error::E_IO_ERROR);
        said.assert_warned(&[says, &target.display().to_string()]);
    }
}

#[test]
fn a_verify_failed_on_its_runtime_reports_that_runtime() {
    #[derive(Default)]
    struct Verdicts(Mutex<Vec<(bool, Option<f64>)>>);
    impl Sink for Verdicts {
        fn event(&self, e: &Event<'_>) {
            if let Event::Verify {
                ok, runtime_secs, ..
            } = e
            {
                self.0.lock().unwrap().push((*ok, *runtime_secs));
            }
        }
    }
    let (_dir, target) = new_movie();
    let sink = Verdicts::default();
    let short = writes(mkv(600.0, Some(120), 1), true);
    assert!(land_through(&OsRemuxIo, (&target, true), &sink, short).is_err());
    assert_eq!(*sink.0.lock().unwrap(), [(false, Some(120.0))]);
}

// A default language that no track of the title has, or that is no language, is said.
#[test]
fn a_default_language_no_track_has_is_reported() {
    for (asked, warns) in [("Germn", true), ("French", true), ("German", false)] {
        let (_, said) = bilingual_remux(StreamChoice::default(), Some(asked));
        let n = said.count(Level::Warn, &[asked]);
        assert_eq!(n > 0, warns, "{asked}: {:?}", said.0);
    }
}

// A remux's own passes move bytes between files: no optical drive's speed cap.
#[test]
fn a_remux_pass_is_not_capped_at_a_drives_speed() {
    let mut speed = file_speed();
    rated(&mut speed, "sync", 1, 1 << 41);
    std::thread::sleep(Duration::from_millis(20));
    let tick = rated(&mut speed, "sync", 1 << 40, 1 << 41);
    assert!(tick.speed_bps > 1024 << 20, "{tick:?}");
}

// A Stop pressed inside an image title's mux reaches it through the mux's own watcher, which
// asks the sink from another thread than the mux's.
#[test]
fn a_stop_inside_an_image_titles_mux_is_seen_by_its_watcher() {
    #[derive(Default)]
    struct StopInMux {
        mux: std::sync::OnceLock<std::thread::ThreadId>,
        seen_elsewhere: AtomicBool,
    }
    impl Sink for StopInMux {
        fn log(&self, _level: Level, msg: &str) {
            if !msg.starts_with("mux: iso://") {
                return;
            }
            self.mux.get_or_init(|| std::thread::current().id());
            let t0 = Instant::now();
            while !self.seen_elsewhere.load(Ordering::SeqCst)
                && t0.elapsed() < Duration::from_secs(10)
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            // The watcher still has to pass it on to the mux.
            std::thread::sleep(Duration::from_millis(100));
        }
        fn should_cancel(&self) -> bool {
            let Some(mux) = self.mux.get() else {
                return false;
            };
            if *mux != std::thread::current().id() {
                self.seen_elsewhere.store(true, Ordering::SeqCst);
            }
            true
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let (opened, _) = opened_image(dir.path());
    let out = dir.path().join("t0.mkv");
    let sink = StopInMux::default();
    let r = mux_image(&opened, &out, &sink);
    assert!(
        sink.seen_elsewhere.load(Ordering::SeqCst),
        "no watcher asked the sink during the mux"
    );
    assert_eq!(r, RipOutcome::Halted);
    assert!(!out.exists(), "a stopped title leaves no file");
}

#[test]
fn a_stop_during_the_key_top_up_is_no_key_refusal() {
    let refused = |e: Error| {
        let said = Said::default();
        let dest = |i: usize| format!("t{i}.mkv");
        let out = refused_up_front(e, &MuxPlan::new(vec![0]), &dest, &said);
        (out, said)
    };
    let (out, said) = refused(Error::Halted);
    assert_eq!(out, RipOutcome::Halted);
    assert_eq!(said.count(Level::Error, &[]), 0, "a Stop is no error");
    assert_eq!(said.count(Level::Info, &["cancelled"]), 1);

    let (_, said) = refused(Error::NoStreams);
    assert_eq!(said.count(Level::Error, &["keys refused"]), 1);
}
