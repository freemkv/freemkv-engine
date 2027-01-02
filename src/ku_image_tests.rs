//! KU-E1 image front-door tests (KU §3.2, §4.2, §12): `open_image_with`, the no-rescan image
//! mux (J14), one resolution per rip, and the E7034 rule (J11, J12).

use crate::image::{ImageSource, OpenImageOptions, open_image_with};
use crate::recovery::mapfile::vid_fingerprint;
use crate::remux::{MuxPlan, remux_iso_sources};
use crate::test_fixtures::{
    Answer, Calls, Damage, Drive, F1, F2, Fx, K1, K2, StopWhen, VID, acquire, bd_image,
    bd_image_sized, clear_folder, factory, fmts_factory, fmts_image, fmts_image_with,
    late_fmts_image, resolve,
};
use crate::{Mapfile, NoopSink, OpenedImage, RipOutcome, mapfile_path_for, mux_image_titles};
use libfreemkv::error::{
    E_AACS_VID_NEEDS_DISC, E_DECRYPT_FAILED, E_FMTS_KEY_MISSING, E_KEY_SERVICE_UNAVAILABLE,
    E_KEYDB_INVALID, E_NO_DISC_KEY,
};
use libfreemkv::keys::{AcquireOptions, ForensicState, KeyRing, KeyScope};
use libfreemkv::{Disc, Error, SectorSource};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

type Key = [u8; 16];

// A disc whose clip and title `i` is keyed `keys[i]`.
fn bd(keys: &[Key]) -> Fx {
    let clips: Vec<Option<Key>> = keys.iter().copied().map(Some).collect();
    bd_image(&clips, keys.len().min(2))
}

// That disc as a drive scanned it, its volume ID `vid`.
fn scanned(keys: &[Key], vid: Key) -> Disc {
    let mut disc = bd(keys).disc;
    disc.aacs.as_mut().unwrap().volume_id = vid;
    disc
}

fn titles(v: &[usize]) -> KeyScope {
    KeyScope::Titles(v.to_vec())
}

// The keys of `scope`, as a keydb that holds `keys` gives them.
fn ring(fx: &Fx, scope: KeyScope, keys: &[Key]) -> KeyRing {
    resolve(fx, scope, &[(Answer::Keydb, keys)], &Calls::default()).unwrap()
}

fn refusal<T>(r: crate::Result<T>) -> Error {
    r.map(|_| ()).unwrap_err()
}

fn is_another_discs(r: crate::Result<OpenedImage>) -> bool {
    matches!(
        r,
        Err(Error::MapfileInvalid {
            kind: "disc-mismatch"
        })
    )
}

fn mux_into(
    dir: &Path,
    opened: &OpenedImage,
    titles: &[usize],
    sink: &dyn crate::Sink,
) -> RipOutcome {
    let dest = |idx: usize| format!("mkv://{}", dir.join(format!("t{idx}.mkv")).display());
    mux_image_titles(opened, &MuxPlan::new(titles.to_vec()), &dest, sink)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The image of a disc, in a directory of its own.
struct Image {
    fx: Fx,
    iso: PathBuf,
    dir: tempfile::TempDir,
}

fn image(fx: Fx) -> Image {
    let dir = tempfile::tempdir().unwrap();
    let iso = fx.write(dir.path(), "d.iso");
    Image { fx, iso, dir }
}

impl Image {
    fn src(&self) -> ImageSource {
        ImageSource::Iso(self.iso.clone())
    }

    fn open(&self, opts: OpenImageOptions) -> crate::Result<OpenedImage> {
        open_image_with(&self.src(), opts)
    }

    /// Muxes `titles` beside the image.
    fn mux(&self, opened: &OpenedImage, titles: &[usize], sink: &dyn crate::Sink) -> RipOutcome {
        mux_into(self.dir.path(), opened, titles, sink)
    }

    fn mux_all(&self, opened: &OpenedImage, titles: &[usize]) {
        let titles_written = titles.len();
        let out = self.mux(opened, titles, &NoopSink);
        assert_eq!(out, RipOutcome::Ok { titles_written });
    }

    /// Zeroes `(lba, sectors)` ranges, as a sweep leaves what it did not read.
    fn zero(&self, ranges: &[(u32, u32)]) {
        let mut bytes = std::fs::read(&self.iso).unwrap();
        for &(s, n) in ranges {
            bytes[s as usize * 2048..(s + n) as usize * 2048].fill(0);
        }
        std::fs::write(&self.iso, bytes).unwrap();
    }

    /// Leaves a sidecar with the header lines `identity`: every sector Finished but the
    /// NonTrimmed ranges `unread`.
    fn sidecar(&self, unread: &[(u32, u32)], identity: &str) {
        let total = self.fx.img.image.len() as u64;
        let path = mapfile_path_for(&self.iso);
        let mut map = Mapfile::create(&path, total, "t").unwrap();
        map.record(0, total, crate::SectorStatus::Finished).unwrap();
        for &(s, n) in unread {
            let (pos, len) = (u64::from(s) * 2048, u64::from(n) * 2048);
            map.record(pos, len, crate::SectorStatus::NonTrimmed)
                .unwrap();
        }
        map.flush().unwrap();
        drop(map);
        let text = std::fs::read_to_string(&path).unwrap();
        let (head, rest) = text.split_once('\n').unwrap();
        std::fs::write(&path, format!("{head}\n{identity}{rest}")).unwrap();
    }

    fn disc_line(&self) -> String {
        let hash = &self.fx.disc.aacs.as_ref().unwrap().disc_hash;
        format!("# freemkv-disc: {hash}\n")
    }

    fn corrupt_sidecar(&self) {
        let text = "# freemkv-vidfp: zz\n0x0 0x800 +\n";
        std::fs::write(mapfile_path_for(&self.iso), text).unwrap();
    }

    fn remux_job(&self, title: Option<usize>) -> crate::RemuxJob {
        crate::RemuxJob {
            iso: self.src(),
            title,
            streams: crate::StreamChoice::default(),
            target: self.dir.path().join("remux.mkv"),
            replace: false,
            default_audio_language: None,
        }
    }

    /// Unit `u` of title 1's clip at `clip`, read from the image with `keys`.
    fn unit(&self, keys: &KeyRing, clip: u32, u: u32) -> Vec<u8> {
        let raw = libfreemkv::FileSectorSource::open(&self.iso).unwrap();
        let mut reader = keys.title_reader(&self.fx.disc, 1, raw).unwrap();
        reader.set_unit_base(clip);
        let mut buf = vec![0u8; 3 * 2048];
        reader
            .read_sectors(clip + u * 3, 3, &mut buf, true)
            .unwrap();
        buf
    }
}

fn vidfp_line() -> String {
    format!("# freemkv-vidfp: {}\n", hex(&vid_fingerprint(&VID)))
}

fn in_clear(unit: &[u8]) -> bool {
    unit.chunks(192).all(|p| p[4] == 0x47)
}

/// What a mux reported: each title's start as `(title, None)`, and each failure with its code.
#[derive(Default)]
struct Told(Mutex<Vec<(usize, Option<u16>)>>);

impl crate::Sink for Told {
    fn event(&self, e: &crate::Event<'_>) {
        let said = match e {
            crate::Event::TitleStart { idx, .. } => (*idx, None),
            crate::Event::TitleDone {
                idx,
                result: Err(e),
                ..
            } => {
                // The whole error, not only its code.
                let typed = e.get_ref().and_then(|e| e.downcast_ref::<Error>());
                let code = typed.unwrap_or_else(|| panic!("typed: {e}")).code();
                assert_eq!(crate::error_code(e), Some(code));
                (*idx, Some(code))
            }
            _ => return,
        };
        self.0.lock().unwrap().push(said);
    }
}

// ── A set the caller holds ──

/// EK13 (J14, the server's staged-ISO regression): a staged ISO whose MPLS and
/// `Unit_Key_RO.inf` sectors were never read (zeroed, marked NonTrimmed in its sidecar)
/// muxes both titles from the drive-scanned disc and its set, byte-equal to the whole
/// image's mux. No rescan: a rescan finds no playlist there. `MuxSource::Iso` opens the
/// file itself, so reads are not counted; the one metadata read is §3.2's key-file check.
#[test]
fn staged_iso_with_damaged_udf_muxes_from_drive_scanned_title() {
    let (whole, staged) = (image(bd(&[K1, K2])), image(bd(&[K1, K2])));
    staged.zero(&staged.fx.metadata);
    staged.sidecar(&staged.fx.metadata, &staged.disc_line());
    let (rescanned, _) = crate::scan_image(&staged.src()).unwrap();
    assert!(rescanned.titles.is_empty(), "fixture: no title to find");

    let set = ring(&whole.fx, titles(&[0, 1]), &[K1, K2]);
    let muxed = [&staged, &whole].map(|image| {
        let opts = OpenImageOptions {
            disc: Some(bd(&[K1, K2]).disc),
            scope: Some(titles(&[0, 1])),
            ..OpenImageOptions::known(set.clone())
        };
        let opened = image.open(opts).unwrap();
        assert!(opened.prescanned && opened.sources.is_none());
        image.mux_all(&opened, &[0, 1]);
        ["t0.mkv", "t1.mkv"].map(|t| {
            let file = image.dir.path().join(t);
            let probe = crate::remux::verify_mkv(&file, &whole.fx.disc.titles[0]).unwrap();
            assert_eq!(probe.tracks.len(), 1, "{t}");
            std::fs::read(file).unwrap()
        })
    });
    assert!(muxed[0] == muxed[1], "byte-equal to the whole image's mux");
}

/// EK14 (KU §3.2 `Known`, §4.2): a set the caller holds is used as-is, with no key-service
/// call, across open and mux.
#[test]
fn known_set_makes_no_key_request() {
    let d = image(bd(&[K1, K2]));
    let calls = Calls::default();
    let online: &[(Answer, &[Key])] = &[(Answer::Online, &[K1, K2])];
    let set = resolve(&d.fx, titles(&[0, 1]), online, &calls).unwrap();
    let asked = calls.len();
    let open = |set| {
        d.open(OpenImageOptions {
            scope: Some(titles(&[0, 1])),
            ..OpenImageOptions::known(set)
        })
    };
    let opened = open(set).unwrap();
    assert!(!opened.prescanned, "no disc given: the image was scanned");
    d.mux_all(&opened, &[0, 1]);
    assert_eq!(calls.len(), asked, "0 requests");

    // One that does not cover the scope refuses.
    let err = refusal(open(ring(&d.fx, titles(&[0]), &[K1])));
    assert_eq!(err.code(), E_NO_DISC_KEY, "{err}");
}

/// A `Known` set opens without a scope for the titles it was resolved over, title 0 or not,
/// and a title it does not cover is still refused.
#[test]
fn a_known_set_without_a_scope_opens_for_its_own_titles() {
    let d = image(bd(&[K1, K2]));
    let opts = OpenImageOptions {
        disc: Some(bd(&[K1, K2]).disc),
        ..OpenImageOptions::known(ring(&d.fx, titles(&[1]), &[K2]))
    };
    let opened = d.open(opts).expect("opens for title 1");
    d.mux_all(&opened, &[1]);
    let told = Told::default();
    d.mux(&opened, &[0], &told);
    let told = told.0.into_inner().unwrap();
    assert_eq!(told.last(), Some(&(0, Some(E_NO_DISC_KEY))));
}

// The drive could not read any anchor of forensic index 1: the set of `scope` is Pending.
fn pending_ring(fx: &Fx, scope: KeyScope, sources: &libfreemkv::KeySourceFactory) -> KeyRing {
    let (clip, _) = fx.img.files[1];
    let mut drive = Drive::new(&fx.img.image);
    drive.set(Damage::Range(clip, clip + 16 * 3));
    let set = acquire(fx, &mut drive, scope, sources).unwrap();
    assert!(set.forensic_pending());
    set
}

/// EK14, FMTS (KS-25, KS-26: evidence, no public spec): a set carrying the forensic keys
/// is used with 0 requests; a set whose forensic keys are Pending, `Seeded`, makes exactly
/// the one anchor request from the image, with the seed's in-memory VID.
#[test]
fn known_set_makes_no_key_request_fmts() {
    let d = image(fmts_image());
    let (clip, _) = d.fx.img.files[1];
    let scope = titles(&[0, 1, 2]);
    let online: &[(Answer, &[Key])] = &[(Answer::Online, &[K1, K2])];
    let open = |opts: OpenImageOptions| {
        let opts = OpenImageOptions {
            disc: Some(fmts_image().disc),
            scope: Some(scope.clone()),
            ..opts
        };
        d.open(opts).unwrap()
    };
    let calls = Calls::default();
    let sources = fmts_factory(online, &[F1, F2], &calls);
    let set = acquire(&d.fx, &mut d.fx.source(), scope.clone(), &sources).unwrap();
    assert!(!set.forensic_pending());
    let asked = calls.len();
    let opened = open(OpenImageOptions::known(set));
    let unit = d.unit(&opened.keys, clip, 0);
    assert_eq!(unit[4], 0x47, "index-1 unit 0 decrypts with the held F1");
    assert_eq!(calls.len(), asked, "0 requests with the forensic set held");

    let pending = pending_ring(&d.fx, scope.clone(), &sources);
    let calls = Calls::default();
    let sources = fmts_factory(online, &[F1, F2], &calls);
    let opened = open(OpenImageOptions::seeded(sources, pending));
    assert!(!opened.keys.forensic_pending());
    let all = calls.all();
    assert_eq!(all.len(), 1, "exactly the one anchor request: {all:?}");
    assert_eq!((calls.forensic(), all[0].who), (1, "online"));
    assert_eq!(all[0].vid, Some(VID), "the seed's in-memory VID (coord 3)");
}

/// A `Known` set whose forensic keys are Pending opens for what does not read the forensic clip,
/// as `preflight` says, and is refused (E7026) for what does.
#[test]
fn a_pending_known_set_opens_only_outside_the_forensic_clip() {
    let d = image(fmts_image());
    let sources = fmts_factory(&[(Answer::Keydb, &[K1, K2])], &[F1, F2], &Calls::default());
    let pending = pending_ring(&d.fx, titles(&[0, 1]), &sources);
    let open = |scope: Option<KeyScope>| {
        d.open(OpenImageOptions {
            disc: Some(fmts_image().disc),
            scope,
            ..OpenImageOptions::known(pending.clone())
        })
    };
    let opened = open(Some(titles(&[0]))).expect("title 0 reads no forensic clip");
    let raw = libfreemkv::FileSectorSource::open(&d.iso).unwrap();
    assert!(opened.keys.title_reader(&opened.disc, 0, raw).is_ok());
    open(Some(KeyScope::None)).expect("a raw mux needs no key");
    for scope in [Some(titles(&[1])), None] {
        let err = refusal(open(scope.clone()));
        assert_eq!(err.code(), E_FMTS_KEY_MISSING, "{scope:?}: {err}");
    }
}

// The drive could not read the forensic segment table, so its set holds no forensic keys. The
// image has the table: the keys are asked for from there, and a source that no longer answers
// leaves the drive's set in use.
#[test]
fn a_segment_table_only_the_image_has_is_resolved_from_it() {
    let d = image(late_fmts_image());
    let (table, _) = d.fx.img.files[2];
    let mut drive = Drive::new(&d.fx.img.image);
    drive.set(Damage::Range(table, table + 1));
    let both: &[(Answer, &[Key])] = &[(Answer::Keydb, &[K1, K2])];
    let scope = titles(&[0, 1, 2]);
    let sources = fmts_factory(both, &[F1, F2], &Calls::default());
    let set = acquire(&d.fx, &mut drive, scope.clone(), &sources).unwrap();
    assert_eq!(set.status().forensic, ForensicState::None);

    let open = |specs: &[(Answer, &[Key])], fmts: &[Key]| {
        let sources = fmts_factory(specs, fmts, &Calls::default());
        let opts = OpenImageOptions {
            disc: Some(late_fmts_image().disc),
            scope: Some(scope.clone()),
            ..OpenImageOptions::seeded(sources, set.clone())
        };
        let (opened, trace) = crate::open_image_with_traced(&d.src(), opts);
        (opened.unwrap(), trace)
    };
    let forensic = |opened: &OpenedImage| opened.keys.status().forensic;
    assert_eq!(forensic(&open(both, &[F1, F2]).0), ForensicState::Resolved);
    assert_eq!(forensic(&open(&[], &[]).0), ForensicState::None);
    // The drive's keys serve, and the trace still says what was asked.
    let (opened, trace) = open(both, &[]);
    assert_eq!(forensic(&opened), ForensicState::None);
    assert!(!trace.keys.is_empty(), "{trace:?}");
    assert_eq!(opened.trace, trace);
}

/// EK14, `Phase::Verify` (KU §5.3; KS-25, KS-26 evidence): an index whose every phase probe
/// faulted at the drive is held as `Verify`. A Known set carrying it makes 0 requests from
/// the image, and each unit is kept decrypted only if it opens clean: here both halves of
/// index 2 open with F2, which only `Verify` decrypts (a resolved phase leaves one half).
#[test]
fn known_set_with_a_verify_phase_decrypts_both_halves() {
    let d = image(fmts_image_with(true));
    let (clip, _) = d.fx.img.files[1];
    let calls = Calls::default();
    let sources = fmts_factory(&[(Answer::Online, &[K1, K2])], &[F1, F2], &calls);
    let mut drive = Drive::new(&d.fx.img.image);
    drive.set(Damage::Range(clip + 20 * 3, clip + 36 * 3));
    let set = acquire(&d.fx, &mut drive, titles(&[1]), &sources).unwrap();
    let asked = calls.len();
    let opts = OpenImageOptions {
        disc: Some(fmts_image_with(true).disc),
        scope: Some(titles(&[1])),
        ..OpenImageOptions::known(set)
    };
    let opened = d.open(opts).unwrap();
    for u in [20, 21] {
        assert!(in_clear(&d.unit(&opened.keys, clip, u)), "index-2 unit {u}");
    }
    assert_eq!(calls.len(), asked, "0 requests from the image");

    // Control: with the phase probes readable, index 2 resolves to Even and unit 21 (odd)
    // is left as ciphertext, so the decrypt above is Verify's.
    let set = acquire(&d.fx, &mut d.fx.source(), titles(&[1]), &sources).unwrap();
    assert!(!in_clear(&d.unit(&set, clip, 21)), "skipped");
}

/// `KeyRing::none()` holds no AACS key, so it never covers an AACS disc's titles
/// (`covers(scope)` alone has no disc): `Seeded(f, none)` resolves, asking once; `Known(none)`
/// refuses E7022 up front. On a clear disc `none()` still covers.
#[test]
fn a_none_set_never_covers_an_aacs_title() {
    let d = image(bd(&[K1]));
    let calls = Calls::default();
    let sources = factory(&[(Answer::Online, &[K1])], &calls);
    let opened = d.open(OpenImageOptions::seeded(sources, KeyRing::none()));
    assert!(opened.expect("Seeded(none) resolves").keys.is_aacs());
    assert_eq!(calls.len(), 1, "the factory was asked once");
    let none = || OpenImageOptions::known(KeyRing::none());
    let err = refusal(d.open(none()));
    assert_eq!(err.code(), E_NO_DISC_KEY, "{err}");
    let folder = d.dir.path().join("clear");
    clear_folder(&folder);
    open_image_with(&ImageSource::Dir(folder), none()).expect("none() covers a clear disc");
}

// ── Resolving from the image ──

/// EK12 (KU §3.2, §7.7 item 2): the engine image front door resolves once and hands the set
/// to every title; nothing asks after the open. `input_options` carries `keys`.
#[test]
fn open_image_resolves_once_and_hands_the_set_to_every_title() {
    let d = image(bd(&[K1, K2, K1]));
    let online: &[(Answer, &[Key])] = &[(Answer::Online, &[K1, K2])];
    let calls = Calls::default();
    let opts = OpenImageOptions {
        scope: Some(titles(&[0, 1, 2])),
        ..OpenImageOptions::resolve(factory(online, &calls))
    };
    let opened = d.open(opts).unwrap();
    assert_eq!(calls.len(), 2, "one request per key group");
    d.mux_all(&opened, &[0, 1, 2]);
    assert_eq!(calls.len(), 2, "0 after open");

    let selection = libfreemkv::StreamSelection {
        audio: libfreemkv::PidFilter::Only(vec![0x1100]),
        subtitle: libfreemkv::PidFilter::Only(Vec::new()),
    };
    let input = opened.input_options(3, selection.clone());
    assert!(input.keys.is_some(), "the set, not banked keys or a fetch");
    assert_eq!(input.title_index, Some(3));
    assert_eq!(input.selection, selection);

    // remux_iso: one open, one resolution round for its title, then the mux.
    let calls = Calls::default();
    let job = d.remux_job(Some(1));
    remux_iso_sources(
        &job,
        factory(online, &calls),
        &NoopSink,
        &crate::Halt::new(),
    )
    .unwrap();
    assert_eq!(calls.len(), 1, "one request, for title 1's group");
    assert!(job.target.exists());
}

/// KU §3.2 / §3.1 `ExtractOptions.keys`: a decrypted-folder extract of an AACS image reads
/// through the rip's set (scope `WholeDisc`), with no disc-banked key, via the engine.
#[test]
fn extract_tree_reads_through_the_key_set() {
    let fx = bd(&[K1]);
    let set = ring(&fx, KeyScope::WholeDisc, &[K1]);
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("tree");
    let (reader, keys) = (&mut fx.source(), (false, Some(&set)));
    let r = crate::test_fixtures::run_tree(&fx.disc, reader, &dest, keys, &NoopSink).unwrap();
    assert!(!r.halted);
    let (s, n) = fx.clip(0);
    let mut got = std::fs::read(dest.join("BDMV/STREAM/00000.m2ts")).unwrap();
    let mut want = fx.img.plain[s as usize * 2048..(s + n) as usize * 2048].to_vec();
    for packet in got.chunks_mut(192).chain(want.chunks_mut(192)) {
        packet[0] &= 0x3F;
    }
    assert!(got == want, "the stream file is decrypted");
}

/// The operator's "why no key": the per-source walk comes back on a refusal too, from both
/// front doors, and matches `OpenedImage.trace` on success.
#[test]
fn the_front_doors_return_the_trace_on_a_refusal() {
    let d = image(bd(&[K1, K2]));
    let specs: &[(Answer, &[Key])] = &[(Answer::Keydb, &[K1]), (Answer::Online, &[K1])];
    let f = factory(specs, &Calls::default());
    let drive = &mut d.fx.source();
    let scope = titles(&[1]);
    let (r, trace) =
        crate::keys::resolve_for_rip_traced(&d.fx.disc, drive, scope.clone(), &f, None, None);
    assert_eq!(refusal(r).code(), E_NO_DISC_KEY);
    let who: Vec<&str> = trace.keys.iter().map(|s| s.who.as_str()).collect();
    assert_eq!(who, ["keydb", "online"], "{trace:?}");

    let opts = OpenImageOptions {
        scope: Some(scope),
        ..OpenImageOptions::resolve(f.clone())
    };
    let (r, trace) = crate::open_image_with_traced(&d.src(), opts);
    assert_eq!(refusal(r).code(), E_NO_DISC_KEY);
    assert_eq!(trace.keys.len(), 2, "{trace:?}");
    let (r, trace) = crate::open_image_with_traced(&d.src(), OpenImageOptions::resolve(f));
    assert_eq!(r.unwrap().trace, trace);
}

/// A halt raised before the open stops it with no work, whether the disc is scanned here or
/// given (J14), and whatever the keys: a held set (`Known`) included.
#[test]
fn an_open_whose_halt_is_raised_is_halted() {
    let d = image(bd(&[K1]));
    let set = ring(&d.fx, titles(&[0]), &[K1]);
    let halt = libfreemkv::Halt::new();
    halt.cancel();
    let calls = Calls::default();
    for prescanned in [false, true] {
        let known = OpenImageOptions::known(set.clone());
        let resolving = OpenImageOptions::resolve(factory(&[(Answer::Keydb, &[K1])], &calls));
        for opts in [known, resolving] {
            let opts = OpenImageOptions {
                disc: prescanned.then(|| bd(&[K1]).disc),
                halt: Some(halt.clone()),
                ..opts
            };
            let err = refusal(d.open(opts));
            assert!(
                matches!(err, Error::Halted),
                "prescanned {prescanned}: {err}"
            );
        }
    }
    assert_eq!(calls.len(), 0, "no key request");
}

// ── When the volume ID is missing ──

/// EK15 (J11, J12; KS-16 "Kvu = AES-G(Km, IDv)", KS-29 the VID "from the media"): a resume
/// that needs the VID asks once without it, then needs the disc (E7034), touching nothing.
#[test]
fn resume_needing_the_vid_asks_once_then_needs_the_disc() {
    let d = image(bd(&[K1]));
    d.sidecar(&[], &(d.disc_line() + &vidfp_line()));
    let open = |disc: Option<Disc>, vid: Option<Key>| {
        let calls = Calls::default();
        let sources = factory(&[(Answer::OnlineNeedsVid, &[K1])], &calls);
        let opts = OpenImageOptions {
            disc,
            vid,
            ..OpenImageOptions::resolve(sources)
        };
        (d.open(opts), calls.all())
    };
    let files = || [&d.iso, &mapfile_path_for(&d.iso)].map(|p| std::fs::read(p).unwrap());
    let before = files();
    // No VID in hand.
    let (r, asked) = open(None, None);
    assert!(matches!(r, Err(Error::AacsVidNeedsDisc)));
    assert_eq!(asked.len(), 1);
    assert!(files() == before, "nothing written");
    // One that is not the sidecar's: another disc, and nothing is asked.
    let (r, asked) = open(None, Some([0x33; 16]));
    assert!(is_another_discs(r));
    assert_eq!(asked.len(), 0);
    // The disc's, as the drive scanned it.
    let (r, asked) = open(Some(scanned(&[K1], VID)), None);
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].vid, Some(VID));
    d.mux_all(&r.unwrap(), &[0]);
    // No raw VID in any file the rip wrote (FK10's scan).
    for e in std::fs::read_dir(d.dir.path()).unwrap() {
        let bytes = std::fs::read(e.unwrap().path()).unwrap();
        assert!(!bytes.windows(16).any(|w| w == VID), "raw VID on disk");
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains(&hex(&VID)), "VID hex on disk");
    }
}

/// SG28 — per spec; do not change without a spec citation — KS-16, KS-29: "Kvu =
/// AES-G(Km, IDv)"; the drive "reads Volume ID … from the media". E7034 only when a piece
/// is Missing, no VID is in hand and the sidecar has a `vidfp`; with the VID, E7022.
///
/// J23 amends it: and only when the VID would actually help, as a Km is obtainable (a keydb
/// reports "matched, Media Key, no VID") or a configured source consumes the VID (online).
/// D8: an all-zero `vid` is no VID, and never hides the scanned disc's real one.
#[test]
fn vid_needed_only_when_no_vid_in_hand_and_disc_has_one() {
    use libfreemkv::spec::keys::{KS_16_KVU, KS_29_VID_FROM_MEDIA};
    assert!(KS_16_KVU.text.contains("Kvu = AES-G(Km, IDv)"));
    assert!(KS_29_VID_FROM_MEDIA.text.contains("from the media"));
    type Case<'a> = (&'a str, &'a [Answer], bool, [Option<Key>; 2], u16);
    let online: &[Answer] = &[Answer::Online];
    let (keydb, no_vid) = (Answer::Keydb, Answer::KeydbKmNoVid);
    // The sources, whether the sidecar has a vidfp, and the VID of the scanned disc and the
    // caller's.
    let cases: [Case<'_>; 9] = [
        ("no VID", online, true, [None; 2], E_AACS_VID_NEEDS_DISC),
        (
            "the caller's",
            online,
            true,
            [None, Some(VID)],
            E_NO_DISC_KEY,
        ),
        ("the disc's", online, true, [Some(VID), None], E_NO_DISC_KEY),
        (
            "the disc's and a zero one",
            online,
            true,
            [Some(VID), Some([0; 16])],
            E_NO_DISC_KEY,
        ),
        ("no vidfp", online, false, [None; 2], E_NO_DISC_KEY),
        (
            "no vidfp, a source that asks for the VID",
            &[Answer::OnlineNeedsVid],
            false,
            [None; 2],
            E_NO_DISC_KEY,
        ),
        (
            "no Km path, no online source",
            &[keydb],
            true,
            [None; 2],
            E_NO_DISC_KEY,
        ),
        (
            "a Km path",
            &[no_vid],
            true,
            [None; 2],
            E_AACS_VID_NEEDS_DISC,
        ),
        (
            "an online source too",
            &[keydb, Answer::Online],
            true,
            [None; 2],
            E_AACS_VID_NEEDS_DISC,
        ),
    ];
    let d = image(bd(&[K1]));
    for (case, sources, vidfp, [disc_vid, vid], code) in cases {
        let vidfp = if vidfp { vidfp_line() } else { String::new() };
        d.sidecar(&[], &(d.disc_line() + &vidfp));
        let specs: Vec<(Answer, &[Key])> = sources.iter().map(|a| (*a, &[][..])).collect();
        let opts = OpenImageOptions {
            disc: disc_vid.map(|v| scanned(&[K1], v)),
            vid,
            ..OpenImageOptions::resolve(factory(&specs, &Calls::default()))
        };
        assert_eq!(refusal(d.open(opts)).code(), code, "{case}");
    }
}

/// Review B-1: with the key service down, an image open over two Missing pieces (the larger
/// title's asked first, the other skipped as the source is dead) refuses with the outage
/// (E7028), never E7022 turned into E7034 ("insert the disc") by the vidfp sidecar.
#[test]
fn an_outage_is_never_e7034() {
    let d = image(bd_image_sized(&[(Some(K1), 10), (Some(K2), 20)], 2));
    d.sidecar(&[], &(d.disc_line() + &vidfp_line()));
    let sources = factory(&[(Answer::Unavailable, &[])], &Calls::default());
    let err = refusal(d.open(OpenImageOptions {
        scope: Some(titles(&[0, 1])),
        ..OpenImageOptions::resolve(sources)
    }));
    assert_eq!(err.code(), E_KEY_SERVICE_UNAVAILABLE, "{err}");
}

// A VID the caller gave beside a seed that covers the open is used when a later title needs
// a key; an all-zero one is no VID and leaves the seed's.
#[test]
fn a_vid_given_with_a_covering_seed_reaches_the_top_up() {
    let d = image(bd(&[K1, K2]));
    let seed = |vid| {
        let sources = factory(&[(Answer::Keydb, &[K1])], &Calls::default());
        let opts = AcquireOptions {
            vid,
            ..Default::default()
        };
        let (drive, ctx) = (&mut d.fx.source(), libfreemkv::Ctx::default());
        KeyRing::acquire_for_disc(&d.fx.disc, drive, titles(&[0]), &sources, opts, &ctx)
            .unwrap()
            .keys
    };
    // The last at the open itself, which the seed does not cover.
    for (seed_vid, given, scope) in [
        (None, VID, None),
        (Some(VID), [0; 16], None),
        (Some(VID), [0; 16], Some(titles(&[0, 1]))),
    ] {
        let calls = Calls::default();
        let sources = factory(&[(Answer::OnlineNeedsVid, &[K2])], &calls);
        let covered = scope.is_none();
        let opts = OpenImageOptions {
            vid: Some(given),
            scope,
            ..OpenImageOptions::seeded(sources, seed(seed_vid))
        };
        let opened = d.open(opts).unwrap();
        assert_eq!(calls.len() == 0, covered, "the seed covers the open");
        let keys = opened.keys_for(&[1], None).expect("keyed with the VID");
        assert!(keys.covers(&titles(&[1])));
        assert_eq!(calls.all().last().unwrap().vid, Some(VID));
    }
}

// ── Whose image it is ──

/// D5 (judgement 6: an identity header that cannot be read is refused, never "no identity"):
/// a sidecar mapfile that exists but does not load refuses the open; only a missing one is
/// no identity. One that cannot be read at all (here a folder in its place) is an I/O error.
#[test]
fn an_unreadable_sidecar_refuses_the_open() {
    let calls = Calls::default();
    let open = |d: &Image| {
        let sources = factory(&[(Answer::Keydb, &[K1])], &calls);
        refusal(d.open(OpenImageOptions::resolve(sources)))
    };
    let d = image(bd(&[K1]));
    d.corrupt_sidecar();
    let err = open(&d);
    assert!(matches!(err, Error::MapfileInvalid { .. }), "{err:?}");
    let d = image(bd(&[K1]));
    std::fs::create_dir(mapfile_path_for(&d.iso)).unwrap();
    let err = open(&d);
    assert!(matches!(err, Error::IoError { .. }), "{err:?}");
    assert_eq!(calls.len(), 0, "refused before any request");
}

/// D4 (KU §3.2 "the disc hash is checked when the image's `Unit_Key_RO.inf` is readable"; §4.4
/// decides otherwise), review minors 5-7: a same-capacity wrong image would decrypt its Keyed
/// pieces to garbage. So the key-file check is skipped only for sectors the sidecar marks
/// unread (a UDF that cannot locate the file counts only if some sector is unread), and only
/// when the sidecar identifies the disc: a disc hash, a `vidfp` with a VID in hand, or legacy
/// key fingerprints a proven key of the set matches (rule 3).
#[test]
fn a_prescanned_image_is_identified_only_by_real_identity() {
    let d = image(bd(&[K1]));
    let set = ring(&d.fx, titles(&[0]), &[K1]);
    let inf = *d.fx.metadata.last().unwrap();
    let last = (d.fx.img.image.len() / 2048) as u32 - 1;
    let anchors = [(256, 1), (last - 256, 1), (last, 1)];
    let open = |vid: Key| {
        d.open(OpenImageOptions {
            disc: Some(scanned(&[K1], vid)),
            ..OpenImageOptions::known(set.clone())
        })
    };
    let (hash, vidfp) = (d.disc_line(), vidfp_line());
    // The legacy prefix is assembled so only `parse_legacy_key_lines` spells it (EK9).
    let uk = |k: &Key| format!("# {}uk: 1:{}\n", "freemkv-", hex(k));
    type Sidecar<'a> = Option<(&'a [(u32, u32)], &'a str)>;
    let check = |case: &str, sidecar: Sidecar<'_>, vid: Key, ours: bool| {
        let _ = std::fs::remove_file(mapfile_path_for(&d.iso));
        if let Some((unread, identity)) = sidecar {
            d.sidecar(unread, identity);
        }
        match open(vid) {
            Ok(_) => assert!(ours, "{case}: opened"),
            Err(e) => assert!(!ours && is_another_discs(Err(e)), "{case}: refused"),
        }
    };
    const NONE: Key = [0; 16];
    // The key file reads as zeros.
    d.zero(&[inf]);
    check("no sidecar", None, NONE, false);
    check("the zeros were read", Some((&[], &hash)), NONE, false);
    check("the key file was not", Some((&[inf], &hash)), NONE, true);
    check("vidfp, no VID", Some((&[inf], &vidfp)), NONE, false);
    check("vidfp and VID", Some((&[inf], &vidfp)), VID, true);
    check("a proven key", Some((&[inf], &uk(&K1))), NONE, true);
    check("no proven key", Some((&[inf], &uk(&K2))), NONE, false);
    // Nor can it be located: every UDF anchor is gone.
    d.zero(&anchors);
    check("no UDF, all read", Some((&[], &hash)), NONE, false);
    check("no UDF, unread", Some((&[(256, 1)], &hash)), NONE, true);
}

/// D6 (J14 holds for `iso://` only): a `dir://` folder muxes through `input()`, which scans
/// the folder, so a pre-scanned disc cannot be honoured there and is refused (E7013, a
/// caller bug, KU §6). A folder opened without one keeps working.
#[test]
fn a_prescanned_disc_is_refused_for_a_folder() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("disc");
    clear_folder(&folder);
    let src = ImageSource::Dir(folder);
    let open = |disc: Option<Disc>| {
        let opts = OpenImageOptions::resolve(factory(&[], &Calls::default()));
        open_image_with(&src, OpenImageOptions { disc, ..opts })
    };
    let err = refusal(open(Some(crate::scan_image(&src).unwrap().0)));
    assert_eq!(err.code(), E_DECRYPT_FAILED, "{err}");
    let out = mux_into(dir.path(), &open(None).unwrap(), &[0], &NoopSink);
    assert_eq!(out, RipOutcome::Ok { titles_written: 1 });
}

// ── Keys for a title beyond the open's scope ──

/// D1 (KU §2.1 invariant 4, "never call the key service twice"): the server muxes one title
/// per `mux_image_titles` call on one opened image. The one top-up is remembered: a later
/// call for another title of the same group asks nothing, the keydb included.
#[test]
fn the_top_up_is_asked_once_across_mux_calls() {
    let d = image(bd(&[K1, K2, K2]));
    let calls = Calls::default();
    let specs: &[(Answer, &[Key])] = &[(Answer::Keydb, &[K1]), (Answer::Online, &[K1, K2])];
    let opened = d.open(OpenImageOptions::resolve(factory(specs, &calls)));
    let opened = opened.unwrap();
    let asked = || (calls.by("keydb"), calls.by("online"));
    assert_eq!(asked(), (1, 0), "the open");
    d.mux_all(&opened, &[1]);
    assert_eq!(asked(), (2, 1), "one top-up for K2");
    d.mux_all(&opened, &[2]);
    d.mux_all(&opened, &[1, 2]);
    assert_eq!(asked(), (2, 1), "never asked again");
}

/// Minor 2: a top-up resolves the union of the held scope and the new titles, so muxing
/// [0], [1], [0] resolves once.
#[test]
fn a_top_up_keeps_the_held_scope() {
    let d = image(bd(&[K1, K2]));
    let sources = factory(&[(Answer::Online, &[K1, K2])], &Calls::default());
    let opened = d.open(OpenImageOptions::resolve(sources)).unwrap();
    let held = opened.keys_for(&[1], None).unwrap();
    assert!(held.covers(&titles(&[0, 1])), "{held:?}");
}

/// Minor 3: when the only gap is forensic keys left Pending at the drive, a top-up over a
/// scope the set already covers cannot fill it: the held set comes back, nothing is asked.
#[test]
fn a_pending_only_gap_is_not_re_resolved() {
    let d = image(fmts_image());
    let calls = Calls::default();
    let sources = fmts_factory(&[(Answer::Keydb, &[K1, K2])], &[F1, F2], &calls);
    let pending = pending_ring(&d.fx, titles(&[0, 1]), &sources);
    let asked = calls.len();
    let disc = fmts_image().disc;
    let opened = OpenedImage::for_test(&d.iso, disc, pending, Some(sources), vec![0, 1]);
    let held = opened.keys_for(&[1], None).unwrap();
    assert!(held.forensic_pending());
    assert_eq!(calls.len(), asked, "keydb not re-asked");
}

/// KU §2.3 step 13 / Stop T31, B1: a Stop before a top-up asks nothing and ends the mux
/// Halted. A top-up that made no request (that one, or one whose image would not open) has not
/// spent the ask: the next call asks and succeeds.
#[test]
fn a_top_up_that_made_no_request_is_not_spent() {
    let d = image(bd(&[K1, K2]));
    let calls = Calls::default();
    let specs: &[(Answer, &[Key])] = &[(Answer::Keydb, &[K1]), (Answer::Online, &[K1, K2])];
    let opened = d.open(OpenImageOptions::resolve(factory(specs, &calls)));
    let opened = opened.unwrap();
    let asked = || (calls.by("keydb"), calls.by("online"));
    let out = d.mux(&opened, &[1], &StopWhen(|| true));
    assert_eq!(out, RipOutcome::Halted);
    let away = d.dir.path().join("away.iso");
    std::fs::rename(&d.iso, &away).unwrap();
    let out = d.mux(&opened, &[1], &NoopSink);
    assert!(matches!(out, RipOutcome::Failed { .. }), "{out:?}");
    std::fs::rename(&away, &d.iso).unwrap();
    assert_eq!(asked(), (1, 0), "no top-up request so far");
    d.mux_all(&opened, &[1]);
    assert_eq!(asked(), (2, 1), "the one top-up");
}

// The title index that plays clip `clip` (`0000{clip}.mpls`): the largest title comes first.
fn title_of(fx: &Fx, clip: usize) -> usize {
    let name = format!("{clip:05}.mpls");
    let mut playlists = fx.disc.titles.iter().map(|t| &t.playlist);
    playlists.position(|p| *p == name).unwrap()
}

/// D3, B1, B-1, minor 2, KU-E1b item 3: a top-up's refusal is reported as the first planned
/// title's failure (TitleStart, then TitleDone with the error), never as the silence a consumer
/// reads as a user Stop. A later call for another title of the group raises the same refusal and
/// asks nothing: not an E7022, which would claim that every source answered. A sidecar that
/// turned unreadable since (only a Missing key reads it, for E7034) does not replace it.
#[test]
fn a_top_up_s_refusal_is_reported_and_remembered() {
    enum Sidecar {
        Vidfp,
        Corrupt,
    }
    use Sidecar::{Corrupt, Vidfp};
    type Case<'a> = (&'a str, &'a [(Answer, &'a [Key])], Sidecar, u16);
    let down: &[(Answer, &[Key])] = &[(Answer::Keydb, &[K1]), (Answer::Unavailable, &[])];
    let needs_vid: &[(Answer, &[Key])] = &[(Answer::Keydb, &[K1]), (Answer::OnlineNeedsVid, &[K2])];
    let unreadable: &[(Answer, &[Key])] = &[(Answer::KeydbThenUnreadable, &[K1])];
    let missing: &[(Answer, &[Key])] = &[(Answer::Online, &[K1])];
    let cases: [Case<'_>; 5] = [
        ("an outage", down, Vidfp, E_KEY_SERVICE_UNAVAILABLE),
        (
            "an outage, corrupt sidecar",
            down,
            Corrupt,
            E_KEY_SERVICE_UNAVAILABLE,
        ),
        ("the VID is needed", needs_vid, Vidfp, E_AACS_VID_NEEDS_DISC),
        (
            "the keydb went unreadable",
            unreadable,
            Vidfp,
            E_KEYDB_INVALID,
        ),
        (
            "no source has it, corrupt sidecar",
            missing,
            Corrupt,
            E_NO_DISC_KEY,
        ),
    ];
    for (case, specs, sidecar, code) in cases {
        let sized = [(Some(K1), 10), (Some(K2), 10), (Some(K2), 20)];
        let d = image(bd_image_sized(&sized, 2));
        let [t0, t1, t2] = [0, 1, 2].map(|clip| title_of(&d.fx, clip));
        d.sidecar(&[], &(d.disc_line() + &vidfp_line()));
        let calls = Calls::default();
        let opts = OpenImageOptions {
            scope: Some(titles(&[t0])),
            ..OpenImageOptions::resolve(factory(specs, &calls))
        };
        let opened = d.open(opts).unwrap_or_else(|e| panic!("{case}: {e}"));
        if matches!(sidecar, Corrupt) {
            d.corrupt_sidecar();
        }
        let told = |titles: &[usize]| {
            let told = Told::default();
            d.mux(&opened, titles, &told);
            told.0.into_inner().unwrap()
        };
        let refused = |t: usize| [(t, None), (t, Some(code))];
        assert_eq!(told(&[t1, t2]), refused(t1), "{case}");
        let asked = calls.len();
        assert_eq!(told(&[t2]), refused(t2), "{case}, remembered");
        assert_eq!(calls.len(), asked, "{case}: the ask was spent");
    }
}

/// D3: the same for a held set that lacks a title, with no source to ask.
#[test]
fn an_up_front_key_refusal_reports_the_first_title_failed() {
    let d = image(bd(&[K1, K2]));
    let narrow = ring(&d.fx, titles(&[0]), &[K1]);
    let opened = d.open(OpenImageOptions::known(narrow)).unwrap();
    let told = Told::default();
    let out = d.mux(&opened, &[1, 0], &told);
    assert!(
        matches!(
            out,
            RipOutcome::Failed { title_index: 1, .. } | RipOutcome::NoKey
        ),
        "{out:?}"
    );
    let want = [(1, None), (1, Some(E_NO_DISC_KEY))];
    assert_eq!(*told.0.lock().unwrap(), want);
}

/// Review minor 2: a first top-up stopped after its request went out spends the ask, but a
/// later call that nobody stopped is not reported as cancelled.
#[test]
fn a_remembered_stop_does_not_cancel_a_later_call() {
    let d = image(bd(&[K1, K2]));
    let calls = Calls::default();
    let specs: &[(Answer, &[Key])] = &[(Answer::Keydb, &[K1]), (Answer::Down, &[K2])];
    let opened = d.open(OpenImageOptions::resolve(factory(specs, &calls)));
    let opened = opened.unwrap();
    let out = d.mux(&opened, &[1], &StopWhen(|| calls.len() >= 3));
    assert_eq!(out, RipOutcome::Halted, "stopped during the retry");
    let asked = calls.len();
    // The spent ask leaves title 1 Missing (E7022); no Stop is raised again.
    assert_eq!(d.mux(&opened, &[1], &NoopSink), RipOutcome::NoKey);
    assert_eq!(calls.len(), asked, "the ask was spent");
}

/// KU §2.3 step 13 / Stop T31, D2: `remux_iso` runs its open, title pick and key top-up under
/// one Stop. Raised before it, no key source is asked; raised once the open's one request is
/// made, nothing more is.
#[test]
fn a_stopped_remux_asks_nothing_more_and_ends_halted() {
    for asked in [0, 1] {
        let d = image(bd(&[K1, K2]));
        let calls = Calls::default();
        let sources = factory(&[(Answer::Online, &[K1, K2])], &calls);
        let job = d.remux_job(Some(1));
        let stop = StopWhen(|| calls.len() >= asked);
        let err = remux_iso_sources(&job, sources, &stop, &crate::Halt::new()).unwrap_err();
        assert!(libfreemkv::is_halt(&err), "after {asked}: {err}");
        assert_eq!(calls.len(), asked);
        assert!(!job.target.exists());
    }
}

/// A title that fails before its output opens leaves the file already at that path.
#[test]
fn a_title_failing_before_output_keeps_the_existing_file() {
    let d = image(bd(&[K1]));
    let set = ring(&d.fx, titles(&[0]), &[K1]);
    let opened = d.open(OpenImageOptions::known(set)).unwrap();
    let out = d.dir.path().join("t0.mkv");
    std::fs::write(&out, b"earlier rip").unwrap();
    // An audio PID the title lacks is refused before the output opens.
    let selection = libfreemkv::StreamSelection {
        audio: libfreemkv::PidFilter::Only(vec![0xFFFE]),
        ..Default::default()
    };
    let mut plan = MuxPlan::new(vec![0]);
    plan.streams = vec![(0, selection)];
    let dest = |_| format!("mkv://{}", out.display());
    let res = mux_image_titles(&opened, &plan, &dest, &NoopSink);
    assert!(matches!(res, RipOutcome::Failed { .. }), "{res:?}");
    assert_eq!(std::fs::read(&out).unwrap(), b"earlier rip");
}
