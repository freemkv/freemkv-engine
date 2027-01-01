use super::*;

fn plan(source: &str, dest: &str) -> Plan {
    Plan {
        source: source.into(),
        dest: dest.into(),
        ..Plan::default()
    }
}

#[test]
fn the_destination_decides_the_chain() {
    assert_eq!(
        plan("disc://", "iso:///o/a.iso").output(),
        Output::Image {
            path: "/o/a.iso".into(),
            null: false
        }
    );
    assert!(matches!(
        plan("disc://", "null://").output(),
        Output::Image { null: true, .. }
    ));
    // `null://` from an image or file is a title mux to the bit bucket.
    assert_eq!(plan("iso:///i.iso", "null://").output(), Output::Titles);
    assert_eq!(
        plan("iso:///i.iso", "dir:///o/tree").output(),
        Output::Tree {
            path: "/o/tree".into()
        }
    );
    assert_eq!(plan("disc://", "mkv:///o/a.mkv").output(), Output::Titles);
}

use crate::test_fixtures::{Answer, Calls, Damage, Drive, K1, K2, bd_image, factory};

fn with<'a>(f: libfreemkv::KeySourceFactory) -> RunWith<'a> {
    RunWith {
        sources: Some(f),
        ..RunWith::default()
    }
}

// iso:// → iso:// through `run`: the decrypted image equals the engine's decrypting
// copy of the same image, with a mapfile beside it (read errors are recorded, not fatal),
// renamed once at the end.
#[test]
fn an_image_plan_copies_the_image_decrypted() {
    let fx = bd_image(&[Some(K1), Some(K2)], 2);
    let dir = tempfile::tempdir().unwrap();
    let src = fx.write(dir.path(), "src.iso");
    let dst = dir.path().join("out.iso");
    let p = plan(
        &format!("iso://{}", src.display()),
        &format!("iso://{}", dst.display()),
    );
    let f = factory(&[(Answer::Keydb, &[K1, K2])], &Calls::default());
    let report = run_with(&p, with(f), &crate::NoopSink).expect("the image copies");
    let Report::Image { copy, names, .. } = report else {
        panic!("an image report")
    };
    assert!(copy.complete, "{copy:?}");
    assert_eq!(
        names,
        Some(libfreemkv::whole_disc::DecryptedNames::Renamed {
            mirror_sectors_restored: 0
        })
    );
    let mut out = libfreemkv::FileSectorSource::open(&dst).unwrap();
    let fs = libfreemkv::read_filesystem(&mut out).unwrap();
    assert!(fs.file_extents(&mut out, "/SCAA/Unit_Key_RO.inf").is_ok());
    assert!(fs.find_dir("/AACS").is_none());
    assert_eq!(
        std::fs::metadata(&dst).unwrap().len(),
        fx.img.image.len() as u64
    );
    assert!(
        crate::mapfile_path_for(&dst).exists(),
        "a resumable copy keeps a mapfile"
    );
    assert!(
        !dst.with_extension("iso.lock").exists(),
        "a finished copy deletes its lock"
    );
}

// A raw image plan asks no key source and copies the ciphertext.
#[test]
fn a_raw_image_plan_asks_no_key_source() {
    let fx = bd_image(&[Some(K1)], 1);
    let dir = tempfile::tempdir().unwrap();
    let src = fx.write(dir.path(), "src.iso");
    let dst = dir.path().join("raw.iso");
    let p = Plan {
        raw: true,
        ..plan(
            &format!("iso://{}", src.display()),
            &format!("iso://{}", dst.display()),
        )
    };
    let calls = Calls::default();
    let f = factory(&[(Answer::Keydb, &[K1])], &calls);
    run_with(&p, with(f), &crate::NoopSink).expect("a raw copy");
    assert_eq!(calls.len(), 0, "no key call for a raw copy");
    assert_eq!(std::fs::read(&dst).unwrap(), fx.img.image);
}

// iso:// → dir:// through `run`: the decrypted tree.
#[test]
fn a_tree_plan_extracts_the_decrypted_folder() {
    let fx = bd_image(&[Some(K1)], 1);
    let dir = tempfile::tempdir().unwrap();
    let src = fx.write(dir.path(), "src.iso");
    let out = dir.path().join("tree");
    let p = plan(
        &format!("iso://{}", src.display()),
        &format!("dir://{}", out.display()),
    );
    let f = factory(&[(Answer::Keydb, &[K1])], &Calls::default());
    let Report::Tree { extract } = run_with(&p, with(f), &crate::NoopSink).expect("extracts")
    else {
        panic!("a tree report")
    };
    let clip = extract
        .files
        .iter()
        .find(|f| f.path.ends_with("00000.m2ts"))
        .expect("the stream file");
    assert!(
        !extract.halted && clip.complete && clip.bytes_unreadable == 0,
        "{extract:?}"
    );
}

// A folder run reports its bytes, from a source it opened and from one the front end holds.
#[test]
fn a_tree_plan_reports_its_progress() {
    let fx = bd_image(&[Some(K1)], 1);
    let dir = tempfile::tempdir().unwrap();
    let src = fx.write(dir.path(), "src.iso");
    let calls = Calls::default();
    let sources = || factory(&[(Answer::Keydb, &[K1])], &calls);
    for held in [false, true] {
        let out = dir.path().join(format!("tree-{held}"));
        let p = plan(
            &format!("iso://{}", src.display()),
            &format!("dir://{}", out.display()),
        );
        let ticks = crate::test_fixtures::Ticks::default();
        let mut reader = fx.source();
        let mut with = RunWith {
            sources: Some(sources()),
            ..RunWith::default()
        };
        if held {
            let scope = libfreemkv::keys::KeyScope::WholeDisc;
            let keys = [(Answer::Keydb, &[K1][..])];
            let set = crate::test_fixtures::resolve(&fx, scope, &keys, &calls).unwrap();
            with.keys = Some(set);
            with.held = Some(Held::Disc {
                disc: &fx.disc,
                reader: &mut reader,
            });
        }
        let Report::Tree { extract } = run_with(&p, with, &ticks).expect("extracts") else {
            panic!("a tree report")
        };
        ticks.assert_extracted(extract.bytes_good + extract.bytes_unreadable);
    }
}

// A decrypting plan with no key opening the disc is refused before any output.
#[test]
fn a_decrypting_plan_with_no_key_writes_nothing() {
    let fx = bd_image(&[Some(K1)], 1);
    let dir = tempfile::tempdir().unwrap();
    let src = fx.write(dir.path(), "src.iso");
    let dst = dir.path().join("none.iso");
    let p = plan(
        &format!("iso://{}", src.display()),
        &format!("iso://{}", dst.display()),
    );
    let f = factory(&[(Answer::Keydb, &[K2])], &Calls::default());
    run_with(&p, with(f), &crate::NoopSink).expect_err("no key opens the disc");
    assert!(!dst.exists(), "refused before any output");
}

// iso:// → mkv:// through `run_with`: the title's keys are acquired over it and the one
// title is muxed into the plan's destination.
#[test]
fn a_title_plan_muxes_its_one_title() {
    let fx = bd_image(&[Some(K1), Some(K2)], 2);
    let dir = tempfile::tempdir().unwrap();
    let src = fx.write(dir.path(), "src.iso");
    let out = dir.path().join("t1.mkv");
    let p = Plan {
        titles: Selection::Titles(vec![1]),
        ..plan(
            &format!("iso://{}", src.display()),
            &format!("mkv://{}", out.display()),
        )
    };
    let f = factory(&[(Answer::Keydb, &[K1, K2])], &Calls::default());
    let Report::Title { outcome } = run_with(&p, with(f), &crate::NoopSink).expect("muxes") else {
        panic!("a title report")
    };
    assert!(outcome.completed, "{outcome:?}");
    assert!(std::fs::metadata(&out).unwrap().len() > 0);
}

// A title run muxes one title: a plan naming several is refused before any output.
#[test]
fn a_title_plan_naming_several_titles_is_refused() {
    let err = run_with(
        &Plan {
            titles: Selection::Titles(vec![0, 1]),
            ..plan("iso:///nowhere.iso", "mkv:///o/a.mkv")
        },
        with(std::sync::Arc::new(Vec::new)),
        &crate::NoopSink,
    )
    .expect_err("several titles");
    assert!(matches!(err, libfreemkv::Error::StreamUrlInvalid { .. }));
}

// Ciphertext belongs in `iso://`: a raw folder tree is refused, never written decrypted.
#[test]
fn a_raw_tree_plan_is_refused() {
    let err = run_with(
        &Plan {
            raw: true,
            ..plan("iso:///nowhere.iso", "dir:///o/tree")
        },
        with(std::sync::Arc::new(Vec::new)),
        &crate::NoopSink,
    )
    .expect_err("a raw tree");
    assert!(matches!(err, libfreemkv::Error::DirRawRejected), "{err:?}");
}

// An image's title is scanned for the plan's stream filter: an unknown language is its
// own refusal (E9083), not an invalid source URL.
#[test]
fn a_title_plan_resolves_its_stream_filter_against_the_image() {
    let fx = bd_image(&[Some(K1), Some(K2)], 2);
    let dir = tempfile::tempdir().unwrap();
    let src = fx.write(dir.path(), "src.iso");
    let out = dir.path().join("t1.mkv");
    let p = Plan {
        titles: Selection::Titles(vec![1]),
        streams: StreamChoice {
            audio: crate::StreamFilter::Langs(vec!["Klingonish".into()]),
            ..StreamChoice::default()
        },
        ..plan(
            &format!("iso://{}", src.display()),
            &format!("mkv://{}", out.display()),
        )
    };
    let f = factory(&[(Answer::Keydb, &[K1, K2])], &Calls::default());
    let err = run_with(&p, with(f), &crate::NoopSink).expect_err("an unknown language");
    assert!(
        matches!(err, libfreemkv::Error::StreamLanguageUnknown { .. }),
        "{err:?}"
    );
    assert!(!out.exists(), "nothing is written");
}

// A raw title of an image reads the ciphertext: no key source is asked.
#[test]
fn a_raw_title_plan_asks_no_key_source() {
    let fx = bd_image(&[Some(K1), Some(K2)], 2);
    let dir = tempfile::tempdir().unwrap();
    let src = fx.write(dir.path(), "src.iso");
    let out = dir.path().join("raw.mkv");
    let p = Plan {
        raw: true,
        titles: Selection::Titles(vec![1]),
        ..plan(
            &format!("iso://{}", src.display()),
            &format!("mkv://{}", out.display()),
        )
    };
    let calls = Calls::default();
    let f = factory(&[(Answer::Keydb, &[K1, K2])], &calls);
    let _ = run_with(&p, with(f), &crate::NoopSink);
    assert_eq!(calls.len(), 0, "no key call for a raw title");
}

// The key-service token never reaches a `Debug` rendering of a plan.
#[test]
fn a_plan_debug_never_prints_the_key_token() {
    let p = Plan {
        keys: KeyParamsData {
            key_auth: Some("s3cret-token".into()),
            key_url: Some("https://me:s3cret-pass@keys.example/?t=s3cret-query".into()),
            ..KeyParamsData::default()
        },
        ..Plan::default()
    };
    let shown = format!("{p:?}");
    assert!(!shown.contains("s3cret-token"), "{shown}");
    assert!(shown.contains("<redacted>"), "{shown}");
    assert!(
        !shown.contains("s3cret-pass") && !shown.contains("s3cret-query"),
        "{shown}"
    );
}

// A title run whose selection needs review is refused with its coded reason (E9086), not
// as an invalid destination URL.
#[test]
fn a_title_run_needing_review_is_its_coded_refusal() {
    let disc = crate::test_fixtures::disc_of(crate::test_fixtures::branch_titles());
    let p = Plan {
        titles: Selection::Episodes,
        ..plan("disc://", "mkv:///o/a.mkv")
    };
    let err = title_index(&p, Some(&disc)).expect_err("needs review");
    assert!(
        matches!(
            err,
            libfreemkv::Error::SelectionReviewRequired {
                reason: "missing-episode-roster"
            }
        ),
        "{err:?}"
    );
    let movie = Plan {
        titles: Selection::MainMovie,
        ..p
    };
    assert_eq!(title_index(&movie, Some(&disc)).ok(), Some(0));
}

// An image or folder title run resolves its selection against the SCANNED disc, never as
// title 0 before the scan: a selection that needs review is refused (E9086) before output.
#[test]
fn an_image_title_run_resolves_its_selection_after_the_scan() {
    let fx = bd_image(&[Some(K1), Some(K2)], 2);
    let dir = tempfile::tempdir().unwrap();
    let iso = fx.write(dir.path(), "src.iso");
    let folder = dir.path().join("tree");
    fx.write_folder(&folder);
    let out = dir.path().join("t.mkv");
    for source in [
        format!("iso://{}", iso.display()),
        format!("dir://{}", folder.display()),
    ] {
        let p = Plan {
            titles: Selection::Episodes,
            ..plan(&source, &format!("mkv://{}", out.display()))
        };
        let f = factory(&[(Answer::Keydb, &[K1, K2])], &Calls::default());
        let err = run_with(&p, with(f), &crate::NoopSink).expect_err("needs review");
        assert!(
            matches!(
                err,
                libfreemkv::Error::SelectionReviewRequired {
                    reason: "missing-episode-roster"
                }
            ),
            "{source}: {err:?}"
        );
        assert!(!out.exists(), "nothing is written");
    }
    // A proved main title still runs from the scan.
    let p = Plan {
        titles: Selection::MainMovie,
        ..plan(
            &format!("iso://{}", iso.display()),
            &format!("mkv://{}", out.display()),
        )
    };
    let f = factory(&[(Answer::Keydb, &[K1, K2])], &Calls::default());
    let Report::Title { outcome } = run_with(&p, with(f), &crate::NoopSink).expect("muxes") else {
        panic!("a title report")
    };
    assert!(outcome.completed, "{outcome:?}");
}

// How a title run over an image is keyed: from the key sources, or raw / with the keys
// held, with a stream filter (so the run opens the image for its title) or keeping every
// stream (so nothing is opened but a selection's scan).
#[derive(Clone, Copy, Debug)]
enum Keying {
    Resolve,
    RawFilter,
    HeldFilter,
    RawAll,
    // Keys held, every stream kept: like `RawAll`, nothing to open for keys or streams.
    HeldAll,
}

const KEYINGS: [Keying; 4] = [
    Keying::Resolve,
    Keying::RawFilter,
    Keying::HeldFilter,
    Keying::RawAll,
];

// A Sink that notes whether a run reached its mux (the engine logs `mux: …` as it starts).
#[derive(Default)]
struct MuxSeen(std::sync::atomic::AtomicBool);

impl crate::Sink for MuxSeen {
    fn log(&self, _: crate::Level, msg: &str) {
        if msg.starts_with("mux: ") {
            self.0.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

// A title run of `titles` from `source` to `out`, keyed by `keying`, under `halt`; and
// whether it reached the mux, past every check of the open.
fn image_title_run(
    fx: &crate::test_fixtures::Fx,
    source: &str,
    out: &std::path::Path,
    titles: Selection,
    keying: Keying,
    halt: Option<libfreemkv::Halt>,
) -> (crate::Result<Report>, bool) {
    let filtered = crate::StreamChoice {
        subtitles: crate::SubtitleFilter {
            forced: crate::StreamFilter::None,
            ..Default::default()
        },
        ..Default::default()
    };
    // Ciphertext muxes to a transport stream, never demuxed into Matroska.
    let raw = matches!(keying, Keying::RawFilter | Keying::RawAll);
    let scheme = if raw { "m2ts" } else { "mkv" };
    let p = Plan {
        titles,
        raw,
        streams: match keying {
            Keying::RawAll | Keying::HeldAll => Default::default(),
            _ => filtered,
        },
        ..plan(source, &format!("{scheme}://{}", out.display()))
    };
    let keys =
        matches!(keying, Keying::HeldFilter | Keying::HeldAll).then(|| held_keys(fx, source));
    let with = RunWith {
        keys,
        halt,
        ..with(factory(&[(Answer::Keydb, &[K1, K2])], &Calls::default()))
    };
    let sink = MuxSeen::default();
    let r = run_with(&p, with, &sink);
    (r, sink.0.load(std::sync::atomic::Ordering::Relaxed))
}

// What a run over a sound image comes to: a completed mux, but a raw one, whose ciphertext
// yields no PES (MuxEmpty, after every open check).
fn sound(keying: Keying) -> &'static str {
    match keying {
        Keying::RawFilter | Keying::RawAll => "MuxEmpty",
        _ => "ok",
    }
}

// The keys a front end holds for `source`: acquired over its own scan's titles (a folder is
// its own disc), else the fixture disc's (a swept image has no key file of its own to scan).
fn held_keys(fx: &crate::test_fixtures::Fx, source: &str) -> libfreemkv::keys::KeyRing {
    let scope = |n: usize| libfreemkv::keys::KeyScope::Titles((0..n).collect());
    let f = factory(&[(Answer::Keydb, &[K1, K2])], &Calls::default());
    // libfreemkv's scan, not the engine's: the scan-count test counts only the run's.
    let scanned = match crate::ImageSource::from_url(source).unwrap() {
        crate::ImageSource::Iso(p) => libfreemkv::scan_iso(&p, Default::default()),
        crate::ImageSource::Dir(p) => libfreemkv::scan_dir(&p, Default::default()),
    };
    let own = scanned.and_then(|(disc, mut reader)| {
        let opts = libfreemkv::keys::AcquireOptions::default();
        let ctx = libfreemkv::Ctx::default();
        let scope = scope(disc.titles.len());
        libfreemkv::keys::KeyRing::acquire_for_disc(&disc, &mut *reader, scope, &f, opts, &ctx)
    });
    own.map(|r| r.keys).unwrap_or_else(|_| {
        crate::test_fixtures::resolve(
            fx,
            scope(2),
            &[(Answer::Keydb, &[K1, K2])],
            &Calls::default(),
        )
        .expect("the fixture's keys")
    })
}

// A run's result as compared across selections: "ok" for a completed mux, else the error.
fn verdict(r: crate::Result<Report>) -> String {
    match r {
        Ok(Report::Title { outcome }) if outcome.completed => "ok".into(),
        Ok(other) => format!("{other:?}"),
        Err(e) => format!("{e:?}"),
    }
}

// `fx` as a disc folder under `root` whose only key file is `/AACS/DUPLICATE/Unit_Key_RO.inf`.
fn duplicate_only_folder(fx: &crate::test_fixtures::Fx, root: &std::path::Path) {
    fx.write_folder(root);
    std::fs::create_dir_all(root.join("AACS/DUPLICATE")).unwrap();
    std::fs::rename(
        root.join("AACS/Unit_Key_RO.inf"),
        root.join("AACS/DUPLICATE/Unit_Key_RO.inf"),
    )
    .unwrap();
}

// The UDF image of the disc folder `root`, written to `iso`.
fn iso_of_folder(root: &std::path::Path, iso: &std::path::Path) {
    use libfreemkv::SectorSource;
    let mut img = libfreemkv::DirImage::open(root).unwrap();
    let mut bytes = vec![0u8; img.capacity_sectors() as usize * 2048];
    for (lba, sector) in bytes.chunks_mut(2048).enumerate() {
        img.read_sectors(lba as u32, 1, sector, false).unwrap();
    }
    std::fs::write(iso, bytes).unwrap();
}

// A sweep's sidecar for `iso`, of `disc`: its hash, every sector read but `unread`.
fn swept_sidecar(disc: &libfreemkv::Disc, iso: &std::path::Path, unread: Option<(u32, u32)>) {
    let total = std::fs::metadata(iso).unwrap().len();
    let mut map = crate::Mapfile::create(&crate::mapfile_path_for(iso), total, "t").unwrap();
    map.record(0, total, crate::SectorStatus::Finished).unwrap();
    if let Some((lba, sectors)) = unread {
        let (pos, len) = (lba as u64 * 2048, sectors as u64 * 2048);
        map.record(pos, len, crate::SectorStatus::NonTrimmed)
            .unwrap();
    }
    map.set_disc_hash(&disc.aacs.as_ref().unwrap().disc_hash);
    map.flush().unwrap();
}

// What a keyed run (one that opens the image) of a parity image comes to.
#[derive(Clone, Copy, Debug)]
enum Expect {
    // The image's mux: [`sound`].
    Sound,
    // Its sidecar does not load (E6011).
    BadSidecar,
    // Its sidecar names another disc (E6011 disc-mismatch).
    Mismatch,
    // Past every check of the open into the mux, where the synthetic HD DVD clip does not
    // demux (MkvInvalid).
    ClipFails,
}

// The parity table's images: (name, source URL, expected), each built under `dir` from `fx`.
fn parity_images(
    fx: &crate::test_fixtures::Fx,
    dir: &std::path::Path,
) -> Vec<(&'static str, String, Expect)> {
    let iso = |name: &str| fx.write(dir, name);
    let url = |scheme: &str, p: &std::path::Path| format!("{scheme}://{}", p.display());
    let key_file = *fx.metadata.last().unwrap();
    let mut images = vec![("valid iso", url("iso", &iso("valid.iso")), Expect::Sound)];
    let folder = dir.join("valid");
    fx.write_folder(&folder);
    images.push(("valid dir", url("dir", &folder), Expect::Sound));
    let dup = dir.join("dup");
    duplicate_only_folder(fx, &dup);
    images.push(("duplicate-only dir", url("dir", &dup), Expect::Sound));
    let dup_iso = dir.join("dup.iso");
    iso_of_folder(&dup, &dup_iso);
    images.push(("duplicate-only iso", url("iso", &dup_iso), Expect::Sound));
    let garbage = iso("garbage.iso");
    std::fs::write(crate::mapfile_path_for(&garbage), "not a mapfile\n\x00\x7f").unwrap();
    images.push((
        "garbage mapfile iso",
        url("iso", &garbage),
        Expect::BadSidecar,
    ));
    let garbage_dir = dir.join("garbage");
    fx.write_folder(&garbage_dir);
    std::fs::write(crate::mapfile_path_for(&garbage_dir), "not a mapfile\n").unwrap();
    images.push((
        "garbage mapfile dir",
        url("dir", &garbage_dir),
        Expect::BadSidecar,
    ));
    let unread = iso("unread.iso");
    swept_sidecar(&fx.disc, &unread, Some(key_file));
    images.push((
        "sidecar marks key file unread",
        url("iso", &unread),
        Expect::Sound,
    ));
    let swept = iso("swept.iso");
    let mut bytes = std::fs::read(&swept).unwrap();
    bytes[key_file.0 as usize * 2048..(key_file.0 + key_file.1) as usize * 2048].fill(0);
    std::fs::write(&swept, bytes).unwrap();
    swept_sidecar(&fx.disc, &swept, Some(key_file));
    images.push((
        "swept key file, sidecar marks it unread",
        url("iso", &swept),
        Expect::Mismatch,
    ));
    let hd = dir.join("hd");
    hddvd_folder(&hd);
    let hd_iso = dir.join("hd.iso");
    iso_of_folder(&hd, &hd_iso);
    images.push((
        "hd dvd iso (VTKF key file)",
        url("iso", &hd_iso),
        Expect::ClipFails,
    ));
    let hd_map = dir.join("hd-map.iso");
    std::fs::copy(&hd_iso, &hd_map).unwrap();
    let (hd_disc, _) = crate::scan_image(&crate::ImageSource::Iso(hd_iso)).unwrap();
    swept_sidecar(&hd_disc, &hd_map, None);
    images.push((
        "hd dvd iso with its sidecar",
        url("iso", &hd_map),
        Expect::ClipFails,
    ));
    images
}

// A non-explicit selection meets exactly the checks and errors of the explicit title it
// resolves to: MainMovie and `Titles([main])` give the same result over every image and
// keying, and each row gives the result it should.
#[test]
fn an_image_title_run_selection_does_not_change_its_checks() {
    let fx = bd_image(&[Some(K1), Some(K2)], 2);
    let main = title_index(
        &Plan {
            titles: Selection::MainMovie,
            ..Plan::default()
        },
        Some(&fx.disc),
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    for (image, source, expect) in parity_images(&fx, dir.path()) {
        for keying in KEYINGS {
            let mut row = Vec::new();
            for titles in [Selection::MainMovie, Selection::Titles(vec![main])] {
                let out = dir.path().join("out.mkv");
                let (r, muxed) = image_title_run(&fx, &source, &out, titles, keying, None);
                row.push((verdict(r), muxed, out.exists()));
                let _ = std::fs::remove_file(&out);
            }
            assert_eq!(
                row[0], row[1],
                "{image}, {keying:?}: MainMovie vs Titles([{main}])"
            );
            // A raw run keeping every stream of an explicit title opens nothing, so a bad
            // sidecar only warns: the BD image's ciphertext mux, MuxEmpty.
            // A refusal of the open never reaches the mux.
            let want = match (expect, keying) {
                (Expect::ClipFails, _) => ("MkvInvalid", true),
                (_, Keying::RawAll) => ("MuxEmpty", true),
                (Expect::Sound, _) => (sound(keying), true),
                (Expect::BadSidecar, _) => ("MapfileInvalid { kind: \"hex\" }", false),
                (Expect::Mismatch, _) => ("MapfileInvalid { kind: \"disc-mismatch\" }", false),
            };
            let got = (row[0].0.as_str(), row[0].1);
            assert_eq!(got, want, "{image}, {keying:?}: (verdict, reached the mux)");
        }
    }
}

// A title run on an image scans it once for a non-explicit selection, whatever it is keyed
// by; an explicit title, or MainMovie keeping every audio (title 0), with neither keys nor a
// title's streams needed (raw, every stream) scans nothing.
#[test]
fn an_image_title_run_scans_the_image_once() {
    let fx = bd_image(&[Some(K1), Some(K2)], 2);
    let dir = tempfile::tempdir().unwrap();
    let iso = fx.write(dir.path(), "src.iso");
    let folder = dir.path().join("tree");
    fx.write_folder(&folder);
    let out = dir.path().join("o.mkv");
    let scans = std::rc::Rc::new(std::cell::Cell::new(0));
    let seen = scans.clone();
    crate::image::scan_hook::set(move |at| {
        if at == crate::image::scan_hook::At::Start {
            seen.set(seen.get() + 1)
        }
    });
    // Once more with the image's sweep record beside it, which finds nothing unread.
    let sources = [
        (format!("iso://{}", iso.display()), false),
        (format!("dir://{}", folder.display()), false),
        (format!("iso://{}", iso.display()), true),
    ];
    for (source, swept) in sources {
        if swept {
            swept_sidecar(&fx.disc, &iso, None);
        }
        for keying in KEYINGS.into_iter().chain([Keying::HeldAll]) {
            for titles in [
                Selection::MainMovie,
                Selection::Longest,
                Selection::Titles(vec![0]),
            ] {
                scans.set(0);
                let (r, _) = image_title_run(&fx, &source, &out, titles.clone(), keying, None);
                assert_eq!(verdict(r), sound(keying), "{source} {titles:?} {keying:?}");
                let want = match (&titles, keying) {
                    (
                        Selection::Titles(_) | Selection::MainMovie,
                        Keying::RawAll | Keying::HeldAll,
                    ) => 0,
                    _ => 1,
                };
                assert_eq!(scans.get(), want, "{source} {titles:?} {keying:?}");
                let _ = std::fs::remove_file(&out);
            }
        }
    }
    crate::image::scan_hook::clear();
}

// A Stop raised before the image scan, as it starts (past the engine's own check, so only
// libfreemkv's scan can stop it) or as it completes ends a non-explicit title run `Halted`
// with no output: the scan itself honours it, and no work follows it.
#[test]
fn a_stop_around_the_image_scan_halts_the_title_run() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum When {
        BeforeScan,
        AtScanStart,
        AtScanEnd,
    }
    use crate::image::scan_hook::{self, At};
    let fx = bd_image(&[Some(K1), Some(K2)], 2);
    let dir = tempfile::tempdir().unwrap();
    let iso = fx.write(dir.path(), "src.iso");
    let folder = dir.path().join("tree");
    fx.write_folder(&folder);
    let out = dir.path().join("o.mkv");
    for source in [
        format!("iso://{}", iso.display()),
        format!("dir://{}", folder.display()),
    ] {
        for keying in [Keying::Resolve, Keying::RawAll] {
            // A raw MainMovie run keeping every stream is title 0 with no scan to stop.
            let selections = match keying {
                Keying::RawAll => vec![Selection::Longest, Selection::Episodes],
                _ => vec![
                    Selection::MainMovie,
                    Selection::Longest,
                    Selection::Episodes,
                ],
            };
            for titles in selections {
                for when in [When::BeforeScan, When::AtScanStart, When::AtScanEnd] {
                    let halt = libfreemkv::Halt::new();
                    if when == When::BeforeScan {
                        halt.cancel();
                    }
                    let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
                    let (log, stop) = (seen.clone(), halt.clone());
                    scan_hook::set(move |at| {
                        log.borrow_mut().push(at);
                        match (when, at) {
                            (When::AtScanStart, At::Start) | (When::AtScanEnd, At::Done) => {
                                stop.cancel()
                            }
                            _ => {}
                        }
                    });
                    let r =
                        image_title_run(&fx, &source, &out, titles.clone(), keying, Some(halt)).0;
                    scan_hook::clear();
                    let case = format!("{source} {titles:?} {keying:?} {when:?}");
                    assert!(
                        matches!(r, Err(libfreemkv::Error::Halted)),
                        "{case}: {}",
                        verdict(r)
                    );
                    let want: &[At] = match when {
                        When::BeforeScan => &[],
                        When::AtScanStart => &[At::Start],
                        When::AtScanEnd => &[At::Start, At::Done],
                    };
                    assert_eq!(*seen.borrow(), want, "{case}");
                    assert!(!out.exists(), "{case}: nothing is written");
                }
            }
        }
    }
}

// Once a title's mux runs, only the run's own watcher asks the Sink for a Stop. It must reach
// the token the mux reads under, whether the front end brought one or not.
#[test]
fn a_stop_from_the_sink_during_the_mux_halts_the_title_run() {
    use libfreemkv::SectorSource;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    // Answers a Stop from the moment the mux starts, past every earlier check.
    struct StopInMux(Arc<AtomicBool>);
    impl crate::Sink for StopInMux {
        fn log(&self, _: crate::Level, msg: &str) {
            if msg.starts_with("mux: ") {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        fn should_cancel(&self) -> bool {
            self.0.load(Ordering::SeqCst)
        }
    }

    // The title's reader, whose first read after the Stop lasts until the watcher has seen it:
    // `halt` cancelled (5 s at most), or without one ten times the watcher's 100 ms poll.
    struct Slow {
        inner: libfreemkv::test_util::MemSource,
        stop: Arc<AtomicBool>,
        halt: Option<libfreemkv::Halt>,
        waited: bool,
    }
    impl SectorSource for Slow {
        fn capacity_sectors(&self) -> u32 {
            self.inner.capacity_sectors()
        }
        fn read_sectors(
            &mut self,
            lba: u32,
            count: u16,
            buf: &mut [u8],
            recovery: bool,
        ) -> Result<usize, libfreemkv::Error> {
            if self.stop.load(Ordering::SeqCst) && !self.waited {
                self.waited = true;
                match &self.halt {
                    Some(halt) => {
                        let t0 = Instant::now();
                        while !halt.is_cancelled() && t0.elapsed() < Duration::from_secs(5) {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }
                    None => std::thread::sleep(Duration::from_secs(1)),
                }
            }
            self.inner.read_sectors(lba, count, buf, recovery)
        }
    }

    let fx = bd_image(&[Some(K1)], 1);
    let keydb = [(Answer::Keydb, &[K1][..])];
    let scope = libfreemkv::keys::KeyScope::Titles(vec![0]);
    let keys = crate::test_fixtures::resolve(&fx, scope, &keydb, &Calls::default()).unwrap();
    let scanned = libfreemkv::ScannedTitle::of(&fx.disc, 0).unwrap();
    let dir = tempfile::tempdir().unwrap();
    for halt in [Some(libfreemkv::Halt::new()), None] {
        let own = halt.is_some();
        let out = dir.path().join(format!("{own}.mkv"));
        let p = plan("disc://", &format!("mkv://{}", out.display()));
        let stop = Arc::new(AtomicBool::new(false));
        let with = RunWith {
            keys: Some(keys.clone()),
            held: Some(Held::Title {
                reader: Box::new(Slow {
                    inner: fx.source(),
                    stop: stop.clone(),
                    halt: halt.clone(),
                    waited: false,
                }),
                title: Box::new(scanned.clone()),
            }),
            title: TitleOptions {
                batch_sectors: 60,
                ..TitleOptions::default()
            },
            halt,
            ..RunWith::default()
        };
        let r = run_with(&p, with, &StopInMux(stop.clone()));
        assert!(stop.load(Ordering::SeqCst), "own token {own}: no mux ran");
        assert!(
            matches!(&r, Ok(Report::Title { outcome }) if outcome.halted && !outcome.completed),
            "own token {own}: the mux ran on: {r:?}"
        );
    }
}

// An HD DVD-shaped disc folder under `root`: `/HVDVD_TS/FEATURE.EVO` (a clear head pack
// with H.264 video and DD+ audio, then scrambled packs) and an `/AACS` directory whose
// only unit-key file is `VTKF000.AACS`, so the disc hash comes from it.
fn hddvd_folder(root: &std::path::Path) {
    fn pes(stream_id: u8, flags: u8, payload: &[u8]) -> Vec<u8> {
        let mut v = vec![0, 0, 1, stream_id];
        v.extend_from_slice(&((3 + payload.len()) as u16).to_be_bytes());
        v.extend_from_slice(&[flags, 0, 0]);
        v.extend_from_slice(payload);
        v
    }
    let pack_header = [0, 0, 1, 0xBA, 0x44, 0, 4, 0, 4, 1, 1, 0x89, 0xC3, 0xF8];
    let mut head = pack_header.to_vec();
    let video = [
        0, 0, 1, 0x67, 0x42, 0, 0x1E, 0xAB, 0xCD, 0, 0, 1, 0x65, 0x88, 0,
    ];
    head.extend(pes(0xE2, 0x80, &video));
    for sub in [0xC0u8, 0xC1] {
        head.extend(pes(0xBD, 0x80, &[sub, 1, 0, 0, 0x0B, 0x77, 0xDE, 0xAD]));
    }
    head.resize(2048, 0xFF);
    let mut evo = head;
    for _ in 0..63 {
        let mut pack = pack_header.to_vec();
        pack.extend(pes(0xE2, 0x80 | 0x30, &[0x5A; 64]));
        pack.resize(2048, 0xFF);
        evo.extend(pack);
    }
    let write = |rel: &str, bytes: &[u8]| {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, bytes).unwrap();
    };
    write("HVDVD_TS/FEATURE.EVO", &evo);
    let vtkf = libfreemkv::test_util::unit_key_ro(
        libfreemkv::aacs::mkb::AacsVersion::V10,
        &[[0xEE; 16]],
        &[1],
    );
    write("AACS/VTKF000.AACS", &vtkf);
    write("AACS/MKBROM.AACS", &[0u8; 2048]);
    // libfreemkv lays out a BD or DVD tree only; the scan reads HVDVD_TS before VIDEO_TS.
    std::fs::create_dir_all(root.join("VIDEO_TS")).unwrap();
}

// A title run over a source whose scan found no titles is the source's refusal (E_NO_STREAMS,
// as libfreemkv's mux of an empty title list), never an invalid destination URL.
#[test]
fn a_title_run_over_a_disc_with_no_titles_is_no_streams() {
    let empty = crate::test_fixtures::disc_of(Vec::new());
    for titles in [
        Selection::MainMovie,
        Selection::Longest,
        Selection::Episodes,
    ] {
        let p = Plan {
            titles: titles.clone(),
            ..plan("iso:///in.iso", "mkv:///o/a.mkv")
        };
        let err = title_index(&p, Some(&empty)).expect_err("no titles");
        assert!(
            matches!(err, libfreemkv::Error::NoStreams),
            "{titles:?}: {err:?}"
        );
    }
}

// A Sink recording each `Event::Keys`: whether it carried a ring.
#[derive(Default)]
struct KeysSeen(std::sync::Mutex<Vec<bool>>);

impl crate::Sink for KeysSeen {
    fn event(&self, e: &crate::Event<'_>) {
        if let crate::Event::Keys { ring, .. } = e {
            self.0.lock().unwrap().push(ring.is_some());
        }
    }
}

// A title run that acquires its keys reports the walk as one `Event::Keys`: with the ring on
// success, without it on a refusal (of the resolve, or of the open before it) and for a loose
// clip's folder lookup. A run that acquires nothing (raw, or keys held) reports none.
#[test]
fn a_title_run_reports_its_key_acquisition() {
    let fx = bd_image(&[Some(K1), Some(K2)], 2);
    let dir = tempfile::tempdir().unwrap();
    let iso = fx.write(dir.path(), "src.iso");
    let source = format!("iso://{}", iso.display());
    let out = dir.path().join("t.mkv");
    let run = |p: &Plan, with: RunWith<'_>| {
        let sink = KeysSeen::default();
        let r = run_with(p, with, &sink);
        let _ = std::fs::remove_file(&out);
        (r.is_ok(), sink.0.into_inner().unwrap())
    };
    let title = |source: &str, raw: bool| Plan {
        titles: Selection::Titles(vec![1]),
        raw,
        ..plan(source, &format!("mkv://{}", out.display()))
    };
    let keyed = || factory(&[(Answer::Keydb, &[K1, K2])], &Calls::default());
    assert_eq!(
        run(&title(&source, false), with(keyed())),
        (true, vec![true])
    );
    let none = factory(&[(Answer::Keydb, &[])], &Calls::default());
    assert_eq!(
        run(&title(&source, false), with(none)),
        (false, vec![false])
    );
    // A sidecar that does not load refuses the open before any key is asked.
    let garbage = fx.write(dir.path(), "garbage.iso");
    std::fs::write(crate::mapfile_path_for(&garbage), "not a mapfile\n").unwrap();
    let bad = format!("iso://{}", garbage.display());
    assert_eq!(
        run(&title(&bad, false), with(keyed())),
        (false, vec![false])
    );
    // A selection the probed disc refuses (review) is a refusal before any key, too.
    let review = Plan {
        titles: Selection::Episodes,
        ..title(&source, false)
    };
    assert_eq!(run(&review, with(keyed())), (false, vec![false]));
    // A loose clip of an encrypted disc folder: its folder's keys.
    let clip = fx.write_folder(&dir.path().join("folder"));
    let m2ts = format!("m2ts://{}", clip.display());
    let (_, seen) = run(&title(&m2ts, false), with(keyed()));
    assert_eq!(seen, vec![true]);
    // Raw, or with the keys held: nothing acquired, nothing reported.
    assert_eq!(
        run(&title(&source, true), with(keyed())).1,
        Vec::<bool>::new()
    );
    let held = RunWith {
        keys: Some(held_keys(&fx, &source)),
        ..with(keyed())
    };
    assert_eq!(run(&title(&source, false), held), (true, Vec::new()));
}

// A MainMovie title run prefers the cut carrying the plan's audio: on a disc whose two
// titles are cuts of one programme, German audio picks the German cut, every audio title 0.
#[test]
fn a_main_movie_title_run_picks_the_audio_preferred_cut() {
    let disc = crate::test_fixtures::disc_of(crate::test_fixtures::branch_titles());
    let movie = |audio| Plan {
        titles: Selection::MainMovie,
        streams: StreamChoice {
            audio,
            ..StreamChoice::default()
        },
        ..plan("iso:///in.iso", "mkv:///o/a.mkv")
    };
    let de = crate::StreamFilter::Langs(vec!["de".into()]);
    assert_eq!(title_index(&movie(de), Some(&disc)).ok(), Some(1));
    let all = crate::StreamFilter::All;
    assert_eq!(title_index(&movie(all), Some(&disc)).ok(), Some(0));
}

// End to end over an image whose two titles are cuts of one programme (the scan's segments
// prove it): a keyed MainMovie title run with German audio muxes the German cut, title 1;
// keeping every audio it muxes title 0.
#[test]
fn a_keyed_main_movie_title_run_muxes_the_audio_preferred_cut() {
    let fx = crate::test_fixtures::branch_image();
    let shared = &fx.disc.titles[1].selection_evidence.segments;
    assert!(
        !shared.is_empty(),
        "the scan describes the cuts by segments"
    );
    let dir = tempfile::tempdir().unwrap();
    let iso = fx.write(dir.path(), "src.iso");
    for (case, (audio, language)) in [
        (crate::StreamFilter::Langs(vec!["de".into()]), "deu"),
        (crate::StreamFilter::All, "eng"),
        (crate::StreamFilter::Indices(vec![1]), "eng"),
    ]
    .into_iter()
    .enumerate()
    {
        let out = dir.path().join(format!("{case}-{language}.mkv"));
        let p = Plan {
            titles: Selection::MainMovie,
            streams: StreamChoice {
                audio,
                ..StreamChoice::default()
            },
            ..plan(
                &format!("iso://{}", iso.display()),
                &format!("mkv://{}", out.display()),
            )
        };
        let f = factory(&[(Answer::Keydb, &[K1, K2])], &Calls::default());
        assert_eq!(muxed_audio(&p, with(f), &out), [language]);
    }
}

// A title run's muxed audio languages, as the output MKV declares them.
fn muxed_audio(p: &Plan, with: RunWith<'_>, out: &std::path::Path) -> Vec<String> {
    let Report::Title { outcome } = run_with(p, with, &crate::NoopSink).expect("muxes") else {
        panic!("a title report")
    };
    assert!(outcome.completed, "{outcome:?}");
    let file = std::io::BufReader::new(std::fs::File::open(out).unwrap());
    let probe = libfreemkv::probe_mkv_with_cues(file).unwrap();
    probe.tracks.into_iter().map(|t| t.language).collect()
}

// A MainMovie run needing neither keys (held) nor the title's streams (the front end's
// selection) still scans for an audio filter: German audio muxes the German cut, not title 0.
#[test]
fn a_held_key_main_movie_run_with_its_own_selection_still_follows_the_audio() {
    let fx = crate::test_fixtures::branch_image();
    let dir = tempfile::tempdir().unwrap();
    let source = format!("iso://{}", fx.write(dir.path(), "src.iso").display());
    let out = dir.path().join("o.mkv");
    let p = Plan {
        titles: Selection::MainMovie,
        streams: StreamChoice {
            audio: crate::StreamFilter::Langs(vec!["de".into()]),
            ..StreamChoice::default()
        },
        ..plan(&source, &format!("mkv://{}", out.display()))
    };
    let with = RunWith {
        keys: Some(held_keys(&fx, &source)),
        title: TitleOptions {
            selection: Some(libfreemkv::StreamSelection::default()),
            ..TitleOptions::default()
        },
        ..RunWith::default()
    };
    assert_eq!(muxed_audio(&p, with, &out), ["deu"]);
}

// An image run's recovery follows the plan's audio filter: on the branch-variant image with
// German audio, every pass reports the German cut as its main title, whether the run takes
// recovery passes, a single one, or one per invocation.
#[test]
fn an_image_run_recovery_reports_the_audio_picked_main_title() {
    #[derive(Default)]
    struct Sizes(std::sync::Mutex<Vec<Option<u64>>>);
    impl crate::Sink for Sizes {
        fn event(&self, e: &crate::Event<'_>) {
            if let crate::Event::Pass(p) = e {
                self.0.lock().unwrap().push(p.main_title_size_bytes);
            }
        }
    }
    let fx = crate::test_fixtures::branch_image();
    let german = Some(fx.disc.titles[1].size_bytes);
    assert_ne!(german, Some(fx.disc.titles[0].size_bytes));
    let dir = tempfile::tempdir().unwrap();
    let src = fx.write(dir.path(), "src.iso");
    let multipass = crate::MultipassOpts {
        max_passes: 2,
        ..Default::default()
    };
    for (n, passes) in [Some(multipass), Some(Default::default()), None]
        .into_iter()
        .enumerate()
    {
        let dst = dir.path().join(format!("{n}.iso"));
        let p = Plan {
            streams: StreamChoice {
                audio: crate::StreamFilter::Langs(vec!["de".into()]),
                ..StreamChoice::default()
            },
            multipass: true,
            ..plan(
                &format!("iso://{}", src.display()),
                &format!("iso://{}", dst.display()),
            )
        };
        let with = RunWith {
            passes,
            ..with(factory(&[(Answer::Keydb, &[K1, K2])], &Calls::default()))
        };
        let sink = Sizes::default();
        run_with(&p, with, &sink).expect("the image copies");
        let sizes = sink.0.into_inner().unwrap();
        assert!(!sizes.is_empty(), "{passes:?}");
        assert!(sizes.iter().all(|&z| z == german), "{passes:?}: {sizes:?}");
    }
}

#[test]
fn key_params_data_round_trips_its_fields() {
    let data = KeyParamsData {
        keydb_path: Some("/k/keydb.cfg".into()),
        key_url: Some("https://keys.example.test/k".into()),
        key_auth: Some("token".into()),
        online_only: true,
        cert_keydb: None,
    };
    let p = data.params();
    assert_eq!(p.keydb_path.as_deref(), Some("/k/keydb.cfg"));
    assert_eq!(p.key_url.as_deref(), Some("https://keys.example.test/k"));
    assert_eq!(p.key_auth.as_deref(), Some("token"));
    assert!(p.online_only);
}

// One list for both: each key setting gives the certificates the sources the keys get, in the
// same order, and `cert_keydb` adds none.
#[test]
fn each_key_setting_gives_certificates_and_keys_the_same_sources() {
    let labels = |s: &[Box<dyn libfreemkv::KeySource>]| -> Vec<&'static str> {
        s.iter().map(|k| k.label()).collect()
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("keydb.cfg");
    let hc = format!(
        "| HC | HOST_PRIV_KEY 0x{} | HOST_CERT 0x{}\n",
        "00".repeat(20),
        "00".repeat(92)
    );
    std::fs::write(&path, hc).unwrap();
    let keydb = || Some(path.display().to_string());
    let url = || Some("https://8.8.8.8/decode".to_string());
    for (keydb_path, key_url, online_only, want) in [
        (keydb(), None, false, vec!["keydb"]),
        (keydb(), url(), false, vec!["keydb", "online"]),
        (keydb(), url(), true, vec!["online"]),
        (None, url(), false, vec!["online"]),
        (None, None, false, vec![]),
    ] {
        let data = KeyParamsData {
            keydb_path,
            key_url,
            online_only,
            cert_keydb: keydb(),
            ..KeyParamsData::default()
        };
        let sources = data.sources();
        assert_eq!(labels(&sources), want, "{data:?}");
        let keys = crate::keys::key_source_factory(&data.params())();
        assert_eq!(labels(&keys), want, "{data:?}");
        // The keydb's own certificate is there; the service is not asked here.
        if want.first() == Some(&"keydb") {
            assert_eq!(sources[0].host_certs(None).len(), 1, "{data:?}");
        }
    }
}

// Both of a run's drive scans need a live drive, so this reads the wiring: the certificates
// come from the factory the run asks for keys, `RunWith::sources` included.
#[test]
fn a_run_scans_its_drive_with_the_sources_it_asks_for_keys() {
    let src = include_str!("plan.rs").replace("\r\n", "\n");
    assert!(src.contains("open_scan_from(target, sources(), plan.raw, halt, &progress)"));
    assert_eq!(
        src.matches("= open_drive(device, plan, sources, ").count(),
        2
    );
    for other in ["open_scan_with(", "open_scan(", "drive_credentials"] {
        assert!(!src.contains(other), "{other}");
    }
}

// The keydb is first read inside the drive's scan; on a pipe nothing writes to, a Stop ends
// that read and with it the scan.
#[cfg(unix)]
#[test]
fn a_stop_ends_a_drive_scan_that_waits_for_its_certificate_source() {
    use std::sync::mpsc::channel;
    let wait = std::time::Duration::from_secs(20);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("keydb.cfg");
    let made = std::process::Command::new("mkfifo").arg(&path).status();
    assert!(made.expect("mkfifo").success());
    let data = KeyParamsData {
        keydb_path: Some(path.display().to_string()),
        ..KeyParamsData::default()
    };
    let image = bd_image(&[Some(K1)], 1).img.image.clone();
    let halt = libfreemkv::Halt::new();
    let (ended, scan_end) = channel();
    let under = halt.clone();
    std::thread::spawn(move || {
        let (t, _fake) = libfreemkv::test_util::FakeTransport::new();
        let drive = libfreemkv::Drive::from_transport(Box::new(t.with_image(image)));
        let opts = libfreemkv::ScanOptions {
            key_sources: data.sources(),
            halt: Some(under),
            ..Default::default()
        };
        let mut session = libfreemkv::DiscSession::from_drive(drive);
        let _ = ended.send(session.scan_with(opts).map(drop));
    });
    // Opening a pipe to write waits for its reader; held open, it gives the reader nothing.
    let (opened, reading) = channel();
    std::thread::spawn(move || {
        let _ = opened.send(std::fs::File::options().write(true).open(&path));
    });
    let writer = reading
        .recv_timeout(wait)
        .expect("the scan reads the keydb");
    assert!(scan_end.try_recv().is_err(), "the scan waits for the keydb");
    halt.cancel();
    let scanned = scan_end.recv_timeout(wait).expect("the Stop ends the read");
    assert!(
        matches!(scanned, Err(libfreemkv::Error::Halted)),
        "{scanned:?}"
    );
    drop(writer);
}

#[test]
fn a_title_run_naming_one_title_twice_is_not_a_single_title() {
    let fx = bd_image(&[Some(K1), Some(K2)], 2);
    let p = Plan {
        titles: crate::Selection::Titles(vec![0, 0]),
        ..plan("iso:///src.iso", "mkv:///out.mkv")
    };
    assert!(title_index(&p, Some(&fx.disc)).is_err());
    let one = Plan {
        titles: crate::Selection::Titles(vec![1]),
        ..plan("iso:///src.iso", "mkv:///out.mkv")
    };
    assert_eq!(title_index(&one, Some(&fx.disc)).unwrap(), 1);
}

#[test]
fn a_loose_clip_is_keyed_only_when_the_run_needs_keys() {
    let dir = tempfile::tempdir().unwrap();
    let clip = bd_image(&[Some(K1)], 1).write_folder(&dir.path().join("enc"));
    let f = factory(&[(Answer::Keydb, &[K1])], &Calls::default());
    let p = plan(&format!("m2ts://{}", clip.display()), "mkv:///out.mkv");
    let watch = Watch {
        sink: &crate::NoopSink,
        dest: &p.dest,
        halt: None,
        events: None,
    };
    let (idx, keys, _) = url_source(&p, false, false, &f, &watch).unwrap();
    assert_eq!(idx, 0);
    assert!(keys.is_none(), "keys were not asked for");
    let (_, keys, _) = url_source(&p, true, false, &f, &watch).unwrap();
    assert!(keys.is_some(), "keys were asked for");
}

#[test]
fn an_image_run_measures_the_title_its_plan_names() {
    #[derive(Default)]
    struct Sizes(std::sync::Mutex<Vec<Option<u64>>>);
    impl crate::Sink for Sizes {
        fn event(&self, e: &crate::Event<'_>) {
            if let crate::Event::Pass(p) = e {
                self.0.lock().unwrap().push(p.main_title_size_bytes);
            }
        }
    }
    let fx = crate::test_fixtures::branch_image();
    let second = Some(fx.disc.titles[1].size_bytes);
    assert_ne!(second, Some(fx.disc.titles[0].size_bytes));
    let dir = tempfile::tempdir().unwrap();
    let src = fx.write(dir.path(), "src.iso");
    let dst = dir.path().join("dst.iso");
    let p = Plan {
        titles: crate::Selection::Titles(vec![1]),
        multipass: true,
        ..plan(
            &format!("iso://{}", src.display()),
            &format!("iso://{}", dst.display()),
        )
    };
    let with = RunWith {
        passes: Some(crate::MultipassOpts {
            max_passes: 2,
            ..Default::default()
        }),
        ..with(factory(&[(Answer::Keydb, &[K1, K2])], &Calls::default()))
    };
    let sink = Sizes::default();
    run_with(&p, with, &sink).expect("the image copies");
    let sizes = sink.0.into_inner().unwrap();
    assert!(!sizes.is_empty());
    assert!(sizes.iter().all(|&z| z == second), "{sizes:?}");
}

#[test]
fn a_stopped_or_wedged_copy_is_never_renamed() {
    let fx = bd_image(&[Some(K1)], 1);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.iso");
    // A live abandoned writer makes an otherwise-ready AACS image report `Kept`.
    let writer = crate::Mapfile::create(&crate::mapfile_path_for(&path), 2048, "t").unwrap();
    writer.disown_handle().disown();
    let copy = |halted| crate::CopyResult {
        bytes_total: 0,
        bytes_good: 0,
        bytes_unreadable: 0,
        bytes_pending: 0,
        recovered_this_pass: 0,
        complete: false,
        halted,
    };
    let eh = crate::EngineHalt::new(&libfreemkv::Halt::new(), None);
    assert!(image_names(&copy(true), None, &eh, &path, &fx.disc).is_none());
    assert!(image_names(&copy(false), None, &eh, &path, &fx.disc).is_some());
    eh.mark_wedged();
    assert!(image_names(&copy(false), None, &eh, &path, &fx.disc).is_none());
    // A recovery has its own verdict, which outranks the run's wedge latch.
    let recovery = |wedged, halted| crate::MultipassResult {
        unreadable_bytes: 0,
        pending_bytes: 0,
        good_bytes: 0,
        main_lost_ms: 0.0,
        lost_bytes: 0,
        severity: crate::DamageSeverity::Clean,
        passes: 1,
        aborted_for_loss: false,
        halted,
        wedged,
        complete: !wedged && !halted,
    };
    for (wedged, halted, named) in [
        (false, false, true),
        (true, false, false),
        (false, true, false),
    ] {
        let r = recovery(wedged, halted);
        let got = image_names(&copy(false), Some(&r), &eh, &path, &fx.disc);
        assert_eq!(got.is_some(), named, "wedged {wedged} halted {halted}");
    }
    drop(writer);
}

// A title run's default audio language, as the user typed it, decides which track of the MKV
// is the default one; without it the disc's first track stays the default.
#[test]
fn a_title_run_marks_the_asked_audio_language_default() {
    use crate::test_fixtures::{add_german_audio, default_flags, resolve};
    let fx = bd_image(&[Some(K1)], 1);
    let keydb = [(Answer::Keydb, &[K1][..])];
    let scope = libfreemkv::keys::KeyScope::Titles(vec![0]);
    let keys = resolve(&fx, scope, &keydb, &Calls::default()).unwrap();
    let mut scanned = libfreemkv::ScannedTitle::of(&fx.disc, 0).unwrap();
    add_german_audio(&mut scanned.title);
    let dir = tempfile::tempdir().unwrap();
    for (asked, german) in [(None, false), (Some("German"), true)] {
        let out = dir.path().join(format!("{german}.mkv"));
        let p = plan("disc://", &format!("mkv://{}", out.display()));
        let with = RunWith {
            keys: Some(keys.clone()),
            held: Some(Held::Title {
                reader: Box::new(fx.source()),
                title: Box::new(scanned.clone()),
            }),
            title: TitleOptions {
                batch_sectors: 60,
                default_audio_language: asked.map(str::to_string),
                ..TitleOptions::default()
            },
            ..RunWith::default()
        };
        run_with(&p, with, &crate::NoopSink).expect("muxes");
        let want = [("eng".to_string(), !german), ("deu".to_string(), german)];
        assert_eq!(default_flags(&out), want, "asked for {asked:?}");
    }
}

// A Sink recording the run's open, key and wedge events by name, and its log lines.
#[derive(Default)]
struct Recorder {
    events: std::sync::Mutex<Vec<&'static str>>,
    logs: std::sync::Mutex<Vec<(crate::Level, String)>>,
}

impl crate::Sink for Recorder {
    fn log(&self, level: crate::Level, msg: &str) {
        self.logs.lock().unwrap().push((level, msg.to_string()));
    }
    fn event(&self, e: &crate::Event<'_>) {
        let name = match e {
            crate::Event::Phase { name: "open" } => "open",
            crate::Event::SourceOpened { .. } => "source",
            crate::Event::Keys { .. } => "keys",
            crate::Event::Recovery(crate::RecoveryEvent::PassDone { wedged: true, .. }) => "wedged",
            _ => return,
        };
        self.events.lock().unwrap().push(name);
    }
}

impl Recorder {
    fn events(&self) -> Vec<&'static str> {
        self.events.lock().unwrap().clone()
    }
    fn lines(&self, level: crate::Level) -> Vec<String> {
        let logs = self.logs.lock().unwrap();
        let at = logs.iter().filter(|l| l.0 == level);
        at.map(|l| l.1.clone()).collect()
    }
}

fn whole_disc_keys(fx: &crate::test_fixtures::Fx) -> libfreemkv::keys::KeyRing {
    let scope = libfreemkv::keys::KeyScope::WholeDisc;
    let keys = [(Answer::Keydb, &[K1, K2][..])];
    crate::test_fixtures::resolve(fx, scope, &keys, &Calls::default()).expect("the keys")
}

// Writing over the image being read truncates it: refused before anything is opened.
#[test]
fn a_run_over_its_own_source_is_refused() {
    let fx = bd_image(&[Some(K1)], 1);
    let dir = tempfile::tempdir().unwrap();
    let src = fx.write(dir.path(), "src.iso");
    let link = dir.path().join("link.iso");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&src, &link).unwrap();
    #[cfg(not(unix))]
    std::fs::hard_link(&src, &link).unwrap();
    for dest in [&src, &link] {
        for passes in [None, Some(crate::MultipassOpts::default())] {
            let p = plan(
                &format!("iso://{}", src.display()),
                &format!("iso://{}", dest.display()),
            );
            let run = RunWith {
                passes,
                ..with(factory(&[(Answer::Keydb, &[K1])], &Calls::default()))
            };
            let r = run_with(&p, run, &crate::NoopSink);
            let case = format!("{} {passes:?}", dest.display());
            assert!(
                matches!(r, Err(libfreemkv::Error::StreamUrlInvalid { .. })),
                "{case}: {r:?}"
            );
            assert!(std::fs::read(&src).unwrap() == fx.img.image, "{case}");
        }
    }
}

// A folder source's own root and disc structure are never written over; a new file beside
// that structure is no part of the source.
#[test]
fn a_run_over_a_folder_sources_own_files_is_refused() {
    let fx = bd_image(&[Some(K1)], 1);
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("disc");
    let clip = fx.write_folder(&folder);
    let before = std::fs::read(&clip).unwrap();
    let source = format!("dir://{}", folder.display());
    let keyed = || with(factory(&[(Answer::Keydb, &[K1])], &Calls::default()));
    for (dest, force) in [
        (format!("m2ts://{}", clip.display()), false),
        (format!("dir://{}", folder.display()), true),
    ] {
        let p = Plan {
            force,
            ..plan(&source, &dest)
        };
        let r = run_with(&p, keyed(), &crate::NoopSink);
        assert!(
            matches!(r, Err(libfreemkv::Error::StreamUrlInvalid { .. })),
            "{dest}: {r:?}"
        );
        assert!(std::fs::read(&clip).unwrap() == before, "{dest}");
    }
    let out = folder.join("Movie.mkv");
    let p = plan(&source, &format!("mkv://{}", out.display()));
    run_with(&p, keyed(), &crate::NoopSink).expect("a new file beside the disc muxes");
    assert!(out.exists());
}

// An HD DVD folder's playlists are part of the source; a like-named folder elsewhere is not.
#[test]
fn a_run_over_an_hd_dvd_folders_playlists_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("hd");
    hddvd_folder(&folder);
    let file = |rel: &str| {
        let p = dir.path().join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, b"playlist").unwrap();
        p
    };
    let xpl = file("hd/ADV_OBJ/VPLST000.XPL");
    for own in [
        &xpl,
        &folder.join("ADV_OBJ"),
        &folder.join("HVDVD_TS/FEATURE.EVO"),
    ] {
        assert!(writes_over(&folder, own), "{}", own.display());
    }
    for other in [
        "hd/Movie.mkv",
        "hd/rips/ADV_OBJ/a.iso",
        "hd/ADV_OBJ_rips/a.iso",
        "ADV_OBJ/a.iso",
    ] {
        assert!(!writes_over(&folder, &file(other)), "{other}");
    }
    let p = plan(
        &format!("dir://{}", folder.display()),
        &format!("iso://{}", xpl.display()),
    );
    let r = run_with(&p, RunWith::default(), &crate::NoopSink);
    assert!(
        matches!(r, Err(libfreemkv::Error::StreamUrlInvalid { .. })),
        "{r:?}"
    );
    assert_eq!(std::fs::read(&xpl).unwrap(), b"playlist");
}

// A held title with no batch size reads with the default one.
#[test]
fn a_held_title_with_no_batch_size_muxes() {
    let fx = bd_image(&[Some(K1)], 1);
    let scanned = libfreemkv::ScannedTitle::of(&fx.disc, 0).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("o.mkv");
    let p = plan("disc://", &format!("mkv://{}", out.display()));
    let run = RunWith {
        keys: Some(whole_disc_keys(&fx)),
        held: Some(Held::Title {
            reader: Box::new(fx.source()),
            title: Box::new(scanned),
        }),
        title: TitleOptions::default(),
        ..RunWith::default()
    };
    run_with(&p, run, &crate::NoopSink).expect("muxes");
}

// A staged scope holds with no recovery passes too: only its sectors are read, and the
// image's mapfile records it.
#[test]
fn a_scoped_image_run_without_passes_reads_only_its_scope() {
    let fx = bd_image(&[Some(K1), Some(K2)], 2);
    let dir = tempfile::tempdir().unwrap();
    let src = fx.write(dir.path(), "src.iso");
    let staged = [fx.clip(0)];
    for (n, (passes, multipass)) in [
        (None, false),
        (None, true),
        (Some(crate::MultipassOpts::default()), false),
    ]
    .into_iter()
    .enumerate()
    {
        let dst = dir.path().join(format!("{n}.iso"));
        let p = Plan {
            multipass,
            ..plan(
                &format!("iso://{}", src.display()),
                &format!("iso://{}", dst.display()),
            )
        };
        let run = RunWith {
            passes,
            scope: Some(&staged),
            ..with(factory(&[(Answer::Keydb, &[K1, K2])], &Calls::default()))
        };
        run_with(&p, run, &crate::NoopSink).expect("the image stages");
        let map = crate::Mapfile::load(&crate::mapfile_path_for(&dst)).unwrap();
        assert!(map.scope().is_some(), "{n}");
        crate::ensure_titles_staged(&dst, &fx.disc, &[0]).expect("title 0 is staged");
        let r = crate::ensure_titles_staged(&dst, &fx.disc, &[1]);
        assert!(
            matches!(r, Err(libfreemkv::Error::ImageScoped { .. })),
            "{n}: {r:?}"
        );
    }
}

// One resumable pass per run over a staged scope: the sweep, then a patch pass over what it
// left, over a scoped map and over a partly swept whole-disc one.
#[test]
fn a_scoped_multipass_run_patches_its_damage_on_the_next_run() {
    let fx = bd_image(&[Some(K1), Some(K2)], 2);
    let keys = whole_disc_keys(&fx);
    let dir = tempfile::tempdir().unwrap();
    let staged = [fx.clip(0)];
    let (at, _) = fx.clip(0);
    let unread = |dst: &std::path::Path| {
        let map = crate::Mapfile::load(&crate::mapfile_path_for(dst)).unwrap();
        (map.scope().is_some(), map.stats().bytes_nontried == 0)
    };
    use crate::SectorStatus::{NonTried, NonTrimmed};
    for (whole_first, clip1) in [(false, NonTried), (true, NonTried), (true, NonTrimmed)] {
        let dst = dir.path().join(format!("{whole_first}-{clip1:?}.iso"));
        let mut drive = Drive::new(&fx.img.image);
        let p = Plan {
            multipass: true,
            ..plan("disc://", &format!("iso://{}", dst.display()))
        };
        let pass = |drive: &mut Drive, scope: Option<&[(u32, u32)]>| {
            let run = RunWith {
                keys: Some(keys.clone()),
                held: Some(Held::Disc {
                    disc: &fx.disc,
                    reader: drive,
                }),
                scope,
                ..RunWith::default()
            };
            let r = run_with(&p, run, &crate::NoopSink).expect("a pass");
            let Report::Image { copy, .. } = r else {
                panic!("an image report")
            };
            copy
        };
        drive.set(Damage::Range(at + 3, at + 4));
        let first = pass(&mut drive, (!whole_first).then_some(&staged[..]));
        assert!(first.bytes_pending > 0, "{first:?}");
        let (s, n) = fx.clip(1);
        let (pos, len) = (u64::from(s) * 2048, u64::from(n) * 2048);
        if whole_first {
            // A whole-disc copy that left clip 1 unread, or damaged.
            let path = crate::mapfile_path_for(&dst);
            let mut map = crate::Mapfile::load(&path).unwrap();
            map.record(pos, len, clip1).unwrap();
            map.flush().unwrap();
        }
        drive.set(Damage::None);
        let second = pass(&mut drive, Some(&staged[..]));
        assert_eq!(second.bytes_pending, 0, "{whole_first}: {second:?}");
        // The scoped map stays scoped; the whole-disc one keeps clip 1 as it was.
        let kept = (!whole_first, !whole_first || clip1 == NonTrimmed);
        assert_eq!(unread(&dst), kept, "{whole_first} {clip1:?}");
        if clip1 == NonTrimmed {
            let map = crate::Mapfile::load(&crate::mapfile_path_for(&dst)).unwrap();
            assert!(map.is_all(pos, len, NonTrimmed), "clip 1 was read");
        }
    }
}

// A unit no key opens stays zeros: the patch pass that reads the last bad sector does not
// make the staged image complete.
#[test]
fn a_staged_patch_pass_over_a_blanked_unit_is_not_complete() {
    for garbled in [false, true] {
        let fx = bd_image(&[Some(K1), Some(K1), Some(K2)], 2);
        let keys = whole_disc_keys(&fx);
        let staged = [fx.clip(0), fx.clip(2)];
        let mut image = fx.img.image.clone();
        if garbled {
            let at = (fx.clip(0).0 + 15) as usize * 2048;
            libfreemkv::test_util::damage_unit_seed(&mut image[at..at + 6144]);
        }
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("o.iso");
        let mut drive = Drive::new(&image);
        let p = Plan {
            multipass: true,
            titles: Selection::Titles(vec![0, 2]),
            ..plan("disc://", &format!("iso://{}", dst.display()))
        };
        let mut pass = |damage| {
            drive.set(damage);
            let run = RunWith {
                keys: Some(keys.clone()),
                held: Some(Held::Disc {
                    disc: &fx.disc,
                    reader: &mut drive,
                }),
                scope: Some(&staged),
                ..RunWith::default()
            };
            let r = run_with(&p, run, &crate::NoopSink).expect("a pass");
            let Report::Image { copy, .. } = r else {
                panic!("an image report")
            };
            copy
        };
        let bad = fx.clip(2).0 + 3;
        let first = pass(Damage::Range(bad, bad + 1));
        assert!(first.bytes_pending > 0, "{first:?}");
        let map = crate::Mapfile::load(&crate::mapfile_path_for(&dst)).unwrap();
        assert_eq!(map.blanked() > 0, garbled, "blanked in the first pass");
        let second = pass(Damage::None);
        assert_eq!(second.bytes_pending, 0, "{second:?}");
        assert_eq!(second.complete, !garbled, "{second:?}");
    }
}

// A one-pass run whose patch pass a transport fault ended says so: its damage is the
// drive's, not the disc's.
#[test]
fn a_one_pass_run_ended_by_a_dead_drive_says_so() {
    let fx = bd_image(&[Some(K1)], 1);
    let keys = whole_disc_keys(&fx);
    let dir = tempfile::tempdir().unwrap();
    let dst = dir.path().join("o.iso");
    let (at, _) = fx.clip(0);
    let mut drive = Drive::new(&fx.img.image);
    let p = Plan {
        multipass: true,
        ..plan("disc://", &format!("iso://{}", dst.display()))
    };
    let mut pass = |damage| {
        drive.set(damage);
        let run = RunWith {
            keys: Some(keys.clone()),
            held: Some(Held::Disc {
                disc: &fx.disc,
                reader: &mut drive,
            }),
            ..RunWith::default()
        };
        let sink = Recorder::default();
        run_with(&p, run, &sink).expect("a pass");
        let warned = sink.lines(crate::Level::Warn);
        let said = warned.iter().filter(|l| l.contains("stopped answering"));
        (sink.events(), said.count())
    };
    let sweep = pass(Damage::Range(at, at + 1));
    assert_eq!(sweep, (Vec::new(), 0), "a damaged sweep is no wedge");
    let patch = pass(Damage::Transport(at, at + 1));
    assert_eq!(patch, (vec!["wedged"], 1));
}

// A recovery that did not complete (aborted for its loss) is no complete copy.
#[test]
fn a_recovery_that_is_not_complete_is_not_a_complete_copy() {
    let result = |complete: bool| crate::MultipassResult {
        unreadable_bytes: 0,
        pending_bytes: 0,
        good_bytes: 1,
        main_lost_ms: 0.0,
        lost_bytes: 0,
        severity: crate::DamageSeverity::Clean,
        passes: 1,
        aborted_for_loss: !complete,
        halted: false,
        wedged: false,
        complete,
    };
    assert!(!recovered_copy(1, &result(false)).complete);
    assert!(recovered_copy(1, &result(true)).complete);
}

// An image or folder run gives its passes to the front end's own listener too.
#[test]
fn an_image_or_folder_run_reports_to_the_front_ends_listener() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let fx = bd_image(&[Some(K1)], 1);
    let dir = tempfile::tempdir().unwrap();
    let src = fx.write(dir.path(), "src.iso");
    for scheme in ["iso", "dir"] {
        let heard = Arc::new(AtomicUsize::new(0));
        let count = heard.clone();
        let listener: Arc<dyn libfreemkv::Events> = Arc::new(move |_: &libfreemkv::Event<'_>| {
            count.fetch_add(1, Ordering::SeqCst);
        });
        let p = plan(
            &format!("iso://{}", src.display()),
            &format!("{scheme}://{}", dir.path().join(scheme).display()),
        );
        let run = RunWith {
            events: Some(listener),
            ..with(factory(&[(Answer::Keydb, &[K1])], &Calls::default()))
        };
        run_with(&p, run, &crate::NoopSink).expect("runs");
        assert!(heard.load(Ordering::SeqCst) > 0, "{scheme}");
    }
}

// The front end's ring opens the source the run opens itself: no key source is asked.
#[test]
fn a_supplied_ring_opens_the_source_without_a_key_source() {
    let fx = bd_image(&[Some(K1)], 1);
    let keys = whole_disc_keys(&fx);
    let dir = tempfile::tempdir().unwrap();
    let src = fx.write(dir.path(), "src.iso");
    for scheme in ["iso", "dir"] {
        let p = plan(
            &format!("iso://{}", src.display()),
            &format!("{scheme}://{}", dir.path().join(scheme).display()),
        );
        let calls = Calls::default();
        let run = RunWith {
            keys: Some(keys.clone()),
            ..with(factory(&[(Answer::Keydb, &[])], &calls))
        };
        let sink = KeysSeen::default();
        run_with(&p, run, &sink).unwrap_or_else(|e| panic!("{scheme}: {e:?}"));
        assert_eq!(calls.len(), 0, "{scheme}");
        assert!(sink.0.into_inner().unwrap().is_empty(), "{scheme}");
    }
}

// An index past the last title is its range error on every route, never a bad URL.
#[test]
fn a_title_past_the_end_is_its_range_error() {
    let fx = bd_image(&[Some(K1), Some(K2)], 2);
    let dir = tempfile::tempdir().unwrap();
    let source = format!("iso://{}", fx.write(dir.path(), "src.iso").display());
    let out = dir.path().join("o.m2ts");
    let past = || Selection::Titles(vec![9]);
    let r = image_title_run(&fx, &source, &out, past(), Keying::RawFilter, None).0;
    assert!(
        matches!(
            r,
            Err(libfreemkv::Error::DiscTitleRange { index: 9, count: 2 })
        ),
        "{r:?}"
    );
    let p = Plan {
        titles: past(),
        ..plan("disc://", "mkv:///o/a.mkv")
    };
    let disc = crate::test_fixtures::disc_of(crate::test_fixtures::branch_titles());
    let r = title_index(&p, Some(&disc));
    assert!(
        matches!(
            r,
            Err(libfreemkv::Error::DiscTitleRange { index: 9, count: 2 })
        ),
        "{r:?}"
    );
    let r = title_index(&p, Some(&crate::test_fixtures::disc_of(Vec::new())));
    assert!(matches!(r, Err(libfreemkv::Error::NoStreams)), "{r:?}");
}

// A stream choice on a container source cannot be honoured, and says so.
#[test]
fn a_filter_on_a_container_says_why() {
    let p = Plan {
        streams: StreamChoice {
            audio: crate::StreamFilter::None,
            ..StreamChoice::default()
        },
        ..plan("m2ts:///nowhere/a.m2ts", "mkv:///o/a.mkv")
    };
    let run = RunWith {
        keys: Some(libfreemkv::keys::KeyRing::none()),
        ..RunWith::default()
    };
    let sink = Recorder::default();
    let r = run_with(&p, run, &sink);
    assert!(
        matches!(r, Err(libfreemkv::Error::StreamUrlInvalid { .. })),
        "{r:?}"
    );
    let said = sink.lines(crate::Level::Error);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("choosing streams"), "{said:?}");
}

// A title run that scans reports its open before its keys; one that needs no scan reports
// none.
#[test]
fn a_title_run_reports_its_open() {
    let fx = bd_image(&[Some(K1), Some(K2)], 2);
    let dir = tempfile::tempdir().unwrap();
    let source = format!("iso://{}", fx.write(dir.path(), "src.iso").display());
    let out = dir.path().join("o.mkv");
    let p = Plan {
        titles: Selection::Titles(vec![0]),
        ..plan(&source, &format!("mkv://{}", out.display()))
    };
    let sink = Recorder::default();
    let keyed = with(factory(&[(Answer::Keydb, &[K1, K2])], &Calls::default()));
    run_with(&p, keyed, &sink).expect("muxes");
    assert_eq!(sink.events(), ["open", "source", "keys"]);
    let held = RunWith {
        keys: Some(held_keys(&fx, &source)),
        ..RunWith::default()
    };
    let sink = Recorder::default();
    run_with(&p, held, &sink).expect("muxes");
    assert!(sink.events().is_empty(), "{:?}", sink.events());
}

// A title run asked for a language the title lacks keeps every audio track.
#[test]
fn a_title_run_for_an_absent_language_keeps_the_audio() {
    let fx = bd_image(&[Some(K1)], 1);
    let dir = tempfile::tempdir().unwrap();
    let source = format!("iso://{}", fx.write(dir.path(), "src.iso").display());
    let out = dir.path().join("o.mkv");
    let p = Plan {
        streams: StreamChoice {
            audio: crate::StreamFilter::Langs(vec!["jpn".into()]),
            ..StreamChoice::default()
        },
        ..plan(&source, &format!("mkv://{}", out.display()))
    };
    let keyed = with(factory(&[(Answer::Keydb, &[K1])], &Calls::default()));
    assert_eq!(muxed_audio(&p, keyed, &out), ["eng"]);
}

// A sidecar staging only title 0's clip, its sectors read but `unread`.
fn staged_to_title_0(fx: &crate::test_fixtures::Fx, iso: &std::path::Path, unread: Option<u32>) {
    swept_sidecar(&fx.disc, iso, None);
    let path = crate::mapfile_path_for(iso);
    let mut map = crate::Mapfile::load(&path).unwrap();
    let (s, n) = fx.clip(0);
    map.set_scope(vec![(u64::from(s) * 2048, u64::from(n) * 2048)]);
    if let Some(lba) = unread {
        let pos = u64::from(lba) * 2048;
        map.record(pos, 2048, crate::SectorStatus::NonTried)
            .unwrap();
    }
    map.flush().unwrap();
}

// A title the staged image does not hold in full would mux zeros: refused, however it is
// keyed, before any output.
#[test]
fn a_title_outside_a_staged_image_is_refused() {
    let fx = bd_image(&[Some(K1), Some(K2)], 2);
    let dir = tempfile::tempdir().unwrap();
    let iso = fx.write(dir.path(), "src.iso");
    let source = format!("iso://{}", iso.display());
    let out = dir.path().join("o.mkv");
    for unread in [None, Some(fx.clip(0).0 + 3)] {
        staged_to_title_0(&fx, &iso, unread);
        for keying in KEYINGS.into_iter().chain([Keying::HeldAll]) {
            for title in [1, 0] {
                let titles = Selection::Titles(vec![title]);
                let r = image_title_run(&fx, &source, &out, titles, keying, None).0;
                let case = format!("title {title} {unread:?} {keying:?}");
                if title == 0 && unread.is_none() {
                    assert_eq!(verdict(r), sound(keying), "{case}");
                } else {
                    assert!(
                        matches!(r, Err(libfreemkv::Error::ImageScoped { .. })),
                        "{case}: {}",
                        verdict(r)
                    );
                    assert!(!out.exists(), "{case}: nothing is written");
                }
                let _ = std::fs::remove_file(&out);
            }
        }
    }
}

// A whole-disc copy stopped part-way records no scope: a title with sectors it never read is
// refused all the same, and one it did read still muxes.
#[test]
fn a_title_never_read_by_a_stopped_copy_is_refused() {
    let fx = bd_image(&[Some(K1), Some(K2)], 2);
    let dir = tempfile::tempdir().unwrap();
    let iso = fx.write(dir.path(), "src.iso");
    swept_sidecar(&fx.disc, &iso, None);
    let path = crate::mapfile_path_for(&iso);
    let mut map = crate::Mapfile::load(&path).unwrap();
    let pos = u64::from(fx.clip(0).0 + 3) * 2048;
    map.record(pos, 2048, crate::SectorStatus::NonTried)
        .unwrap();
    map.flush().unwrap();
    let source = format!("iso://{}", iso.display());
    let out = dir.path().join("o.mkv");
    for keying in KEYINGS.into_iter().chain([Keying::HeldAll]) {
        let titles = Selection::Titles(vec![0]);
        let r = image_title_run(&fx, &source, &out, titles, keying, None).0;
        assert!(
            matches!(r, Err(libfreemkv::Error::ImageScoped { .. })),
            "{keying:?}: {}",
            verdict(r)
        );
        assert!(!out.exists(), "{keying:?}: nothing is written");
        let titles = Selection::Titles(vec![1]);
        let r = image_title_run(&fx, &source, &out, titles, keying, None).0;
        assert_eq!(verdict(r), sound(keying), "{keying:?}");
        let _ = std::fs::remove_file(&out);
    }
}

// An image cut since it was swept: a title past the cut is refused, and nothing is written.
#[test]
fn a_title_past_the_end_of_a_cut_image_is_refused_before_the_mux() {
    let fx = bd_image(&[Some(K1), Some(K2)], 2);
    let dir = tempfile::tempdir().unwrap();
    let iso = fx.write(dir.path(), "src.iso");
    swept_sidecar(&fx.disc, &iso, None);
    let (start, sectors) = fx.clip(1);
    let image = std::fs::OpenOptions::new().write(true).open(&iso).unwrap();
    image
        .set_len(u64::from(start + sectors / 2) * 2048)
        .unwrap();
    drop(image);
    let source = format!("iso://{}", iso.display());
    let out = dir.path().join("o.mkv");
    for keying in [Keying::Resolve, Keying::RawAll] {
        let titles = Selection::Titles(vec![1]);
        let r = image_title_run(&fx, &source, &out, titles, keying, None).0;
        assert!(
            matches!(r, Err(libfreemkv::Error::ImageTruncated { .. })),
            "{keying:?}: {}",
            verdict(r)
        );
        assert!(!out.exists(), "{keying:?}: nothing is written");
    }
}

// A folder that holds something is written into only when forced.
#[test]
fn force_decides_a_non_empty_folder() {
    let fx = bd_image(&[Some(K1)], 1);
    let dir = tempfile::tempdir().unwrap();
    let src = fx.write(dir.path(), "src.iso");
    let out = dir.path().join("tree");
    std::fs::create_dir(&out).unwrap();
    let kept = out.join("note.txt");
    std::fs::write(&kept, b"mine").unwrap();
    for force in [false, true] {
        let p = Plan {
            force,
            ..plan(
                &format!("iso://{}", src.display()),
                &format!("dir://{}", out.display()),
            )
        };
        let keyed = with(factory(&[(Answer::Keydb, &[K1])], &Calls::default()));
        let r = run_with(&p, keyed, &crate::NoopSink);
        if force {
            r.expect("forced");
        } else {
            assert!(matches!(r, Err(libfreemkv::Error::DirNotEmpty)), "{r:?}");
            assert_eq!(std::fs::read(&kept).unwrap(), b"mine");
        }
    }
}

// A caller that holds the image's lock itself runs without taking it again.
#[test]
fn a_locked_run_does_not_wait_for_the_lock_its_caller_holds() {
    let fx = bd_image(&[Some(K1)], 1);
    let dir = tempfile::tempdir().unwrap();
    let src = fx.write(dir.path(), "src.iso");
    let dst = dir.path().join("o.iso");
    let halt = libfreemkv::Halt::new();
    let _held = libfreemkv::io::artifact_lock::ArtifactLock::acquire(&dst, &[], &halt).unwrap();
    let p = plan(
        &format!("iso://{}", src.display()),
        &format!("iso://{}", dst.display()),
    );
    let run = RunWith {
        locked: true,
        ..with(factory(&[(Answer::Keydb, &[K1])], &Calls::default()))
    };
    run_with(&p, run, &crate::NoopSink).expect("runs under the caller's lock");
}

// `skip_errors` decides whether a title mux goes past an unreadable read.
#[test]
fn skip_errors_reaches_the_mux() {
    let fx = bd_image(&[Some(K1)], 1);
    let keys = whole_disc_keys(&fx);
    let dir = tempfile::tempdir().unwrap();
    let (at, _) = fx.clip(0);
    for skip_errors in [true, false] {
        let drive = Drive::new(&fx.img.image);
        drive.set(Damage::Range(at + 12, at + 15));
        let out = dir.path().join(format!("{skip_errors}.mkv"));
        let p = plan("disc://", &format!("mkv://{}", out.display()));
        let run = RunWith {
            keys: Some(keys.clone()),
            held: Some(Held::Title {
                reader: Box::new(drive),
                title: Box::new(libfreemkv::ScannedTitle::of(&fx.disc, 0).unwrap()),
            }),
            title: TitleOptions {
                skip_errors,
                batch_sectors: 60,
                ..TitleOptions::default()
            },
            ..RunWith::default()
        };
        let r = run_with(&p, run, &crate::NoopSink);
        if skip_errors {
            let Ok(Report::Title { outcome }) = r else {
                panic!("the read is skipped")
            };
            assert!(outcome.errors > 0, "{outcome:?}");
        } else {
            assert!(r.is_err(), "the read fails the mux");
        }
    }
}

// A disc folder reached through a link is the source's all the same.
#[cfg(unix)]
#[test]
fn a_run_over_a_folder_sources_linked_files_is_refused() {
    let fx = bd_image(&[Some(K1)], 1);
    for linked in ["BDMV", "BDMV/STREAM", "BDMV/STREAM/00000.m2ts"] {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("disc");
        let clip = fx.write_folder(&folder);
        let before = std::fs::read(&clip).unwrap();
        let elsewhere = dir.path().join("elsewhere");
        std::fs::rename(folder.join(linked), &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, folder.join(linked)).unwrap();
        let p = plan(
            &format!("dir://{}", folder.display()),
            &format!("m2ts://{}", clip.display()),
        );
        let keyed = with(factory(&[(Answer::Keydb, &[K1])], &Calls::default()));
        let r = run_with(&p, keyed, &crate::NoopSink);
        assert!(
            matches!(r, Err(libfreemkv::Error::StreamUrlInvalid { .. })),
            "{linked}: {r:?}"
        );
        assert!(std::fs::read(&clip).unwrap() == before, "{linked}");
    }
}

// An image cut since its sweep cannot be patched: the next run reads the lost part again.
#[test]
fn a_scoped_multipass_run_over_a_cut_image_reads_it_again() {
    let fx = bd_image(&[Some(K1), Some(K2)], 2);
    let keys = whole_disc_keys(&fx);
    let dir = tempfile::tempdir().unwrap();
    let dst = dir.path().join("o.iso");
    let staged = [fx.clip(0)];
    let (at, _) = fx.clip(0);
    let mut drive = Drive::new(&fx.img.image);
    let p = Plan {
        multipass: true,
        ..plan("disc://", &format!("iso://{}", dst.display()))
    };
    let mut pass = |damage| {
        drive.set(damage);
        let run = RunWith {
            keys: Some(keys.clone()),
            held: Some(Held::Disc {
                disc: &fx.disc,
                reader: &mut drive,
            }),
            scope: Some(&staged),
            ..RunWith::default()
        };
        let r = run_with(&p, run, &crate::NoopSink).expect("a pass");
        let Report::Image { copy, .. } = r else {
            panic!("an image report")
        };
        copy
    };
    assert!(pass(Damage::Range(at + 3, at + 4)).bytes_pending > 0);
    let image = std::fs::OpenOptions::new().write(true).open(&dst).unwrap();
    image.set_len(u64::from(at) * 2048).unwrap();
    let second = pass(Damage::None);
    assert_eq!(second.bytes_pending, 0, "{second:?}");
}

// A run that reads an image without opening it says so when its mapfile does not load.
#[test]
fn a_title_run_that_opens_nothing_warns_of_an_unreadable_mapfile() {
    let fx = bd_image(&[Some(K1)], 1);
    let dir = tempfile::tempdir().unwrap();
    let iso = fx.write(dir.path(), "src.iso");
    let source = format!("iso://{}", iso.display());
    for bad in [false, true] {
        if bad {
            std::fs::write(crate::mapfile_path_for(&iso), "not a mapfile\n").unwrap();
        }
        for (raw, scheme, want) in [(true, "m2ts", "MuxEmpty"), (false, "mkv", "ok")] {
            let out = dir.path().join(format!("o.{scheme}"));
            let p = Plan {
                titles: Selection::Titles(vec![0]),
                raw,
                ..plan(&source, &format!("{scheme}://{}", out.display()))
            };
            let with = RunWith {
                keys: (!raw).then(|| held_keys(&fx, &source)),
                ..with(factory(&[(Answer::Keydb, &[K1])], &Calls::default()))
            };
            let sink = Recorder::default();
            let r = run_with(&p, with, &sink);
            assert_eq!(verdict(r), want, "bad map {bad}, raw {raw}");
            let lines = sink.lines(crate::Level::Warn);
            let warned = lines.iter().any(|l| l.contains("mapfile"));
            assert_eq!(warned, bad, "raw {raw}: {lines:?}");
        }
    }
}

// The mapfile stops loading while the image is scanned for it: the copy read before decides.
#[test]
fn a_title_run_judges_by_the_mapfile_it_read_before_its_scan() {
    use crate::image::scan_hook::{self, At};
    let fx = bd_image(&[Some(K1)], 1);
    for unread in [None, Some(fx.clip(0).0 + 3)] {
        let dir = tempfile::tempdir().unwrap();
        let iso = fx.write(dir.path(), "src.iso");
        let source = format!("iso://{}", iso.display());
        let keys = held_keys(&fx, &source);
        staged_to_title_0(&fx, &iso, unread);
        let sidecar = crate::mapfile_path_for(&iso);
        scan_hook::set(move |at| {
            if at == At::Done {
                std::fs::write(&sidecar, "not a mapfile\n").unwrap();
            }
        });
        let out = dir.path().join("o.mkv");
        let p = Plan {
            titles: Selection::Titles(vec![0]),
            ..plan(&source, &format!("mkv://{}", out.display()))
        };
        let run = RunWith {
            keys: Some(keys),
            ..with(factory(&[(Answer::Keydb, &[K1])], &Calls::default()))
        };
        let r = run_with(&p, run, &crate::NoopSink);
        scan_hook::clear();
        match unread {
            None => assert_eq!(verdict(r), "ok"),
            Some(_) => assert!(
                matches!(r, Err(libfreemkv::Error::ImageScoped { .. })),
                "{}",
                verdict(r)
            ),
        }
    }
}

// An open of `iso` with the caller's scan `disc`, up to its keys.
fn probe_with(iso: &std::path::Path, disc: libfreemkv::Disc) -> crate::Result<()> {
    let opts = crate::OpenImageOptions {
        disc: Some(disc),
        ..crate::OpenImageOptions::known(libfreemkv::keys::KeyRing::none())
    };
    let src = crate::ImageSource::Iso(iso.to_path_buf());
    crate::image::probe_image(&src, opts).map(|_| ())
}

fn disc_mismatch(r: &crate::Result<()>) -> bool {
    matches!(
        r,
        Err(libfreemkv::Error::MapfileInvalid {
            kind: "disc-mismatch"
        })
    )
}

// The scan hashes whichever key file it can: an HD DVD's `VTKF*.AACS`, or a BD's duplicate
// when that is the only copy. Another disc's image holds no file with that hash.
#[test]
fn an_image_opens_with_its_discs_scan_whichever_key_file_names_it() {
    let fx = bd_image(&[Some(K1)], 1);
    for (hddvd, key_file) in [
        (true, "AACS/VTKF000.AACS"),
        (false, "AACS/DUPLICATE/Unit_Key_RO.inf"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("disc");
        if hddvd {
            hddvd_folder(&folder);
        } else {
            duplicate_only_folder(&fx, &folder);
        }
        let iso = dir.path().join("a.iso");
        iso_of_folder(&folder, &iso);
        let src = crate::ImageSource::Iso(iso.clone());
        let scan = || crate::scan_image(&src).unwrap().0;
        assert!(scan().intrinsic_id().is_some(), "{key_file}");
        probe_with(&iso, scan()).unwrap_or_else(|e| panic!("{key_file}: {e:?}"));
        let path = folder.join(key_file);
        let mut bytes = std::fs::read(&path).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        std::fs::write(&path, bytes).unwrap();
        let other = dir.path().join("b.iso");
        iso_of_folder(&folder, &other);
        let r = probe_with(&other, scan());
        assert!(disc_mismatch(&r), "{key_file}: {r:?}");
    }
}

// The engine's decrypted image names its `AACS` folder `SCAA`: it still opens with the scan
// of the disc it came from, and muxes as the encrypted image does.
#[test]
fn a_decrypted_image_opens_with_the_scan_of_its_disc() {
    let fx = bd_image(&[Some(K1), Some(K2)], 2);
    let dir = tempfile::tempdir().unwrap();
    let src = fx.write(dir.path(), "src.iso");
    let dst = dir.path().join("out.iso");
    let p = plan(
        &format!("iso://{}", src.display()),
        &format!("iso://{}", dst.display()),
    );
    let f = factory(&[(Answer::Keydb, &[K1, K2])], &Calls::default());
    run_with(&p, with(f), &crate::NoopSink).expect("the image copies");
    let mut out = libfreemkv::FileSectorSource::open(&dst).unwrap();
    let fs = libfreemkv::read_filesystem(&mut out).unwrap();
    assert!(fs.find_dir("/AACS").is_none());

    let scan = || bd_image(&[Some(K1), Some(K2)], 2).disc;
    probe_with(&dst, scan()).expect("the disc's own decrypted image");
    let mut other = scan();
    other.aacs.as_mut().unwrap().disc_hash = format!("0x{}", "00".repeat(20));
    let r = probe_with(&dst, other);
    assert!(disc_mismatch(&r), "{r:?}");

    let scope = libfreemkv::keys::KeyScope::Titles(vec![0, 1]);
    let keydb = [(Answer::Keydb, &[K1, K2][..])];
    let set = crate::test_fixtures::resolve(&fx, scope.clone(), &keydb, &Calls::default()).unwrap();
    let mux = |iso: &std::path::Path, to: &std::path::Path| {
        let opts = crate::OpenImageOptions {
            disc: Some(scan()),
            scope: Some(scope.clone()),
            ..crate::OpenImageOptions::known(set.clone())
        };
        let source = crate::ImageSource::Iso(iso.to_path_buf());
        let opened = crate::open_image_with(&source, opts).expect("opens");
        let dest = |i: usize| format!("mkv://{}", to.join(format!("t{i}.mkv")).display());
        let titles = crate::remux::MuxPlan::new(vec![0, 1]);
        let r = crate::mux_image_titles(&opened, &titles, &dest, &crate::NoopSink);
        assert_eq!(r, crate::RipOutcome::Ok { titles_written: 2 });
    };
    let got = tempfile::tempdir().unwrap();
    let want = tempfile::tempdir().unwrap();
    mux(&dst, got.path());
    mux(&src, want.path());
    for t in ["t0.mkv", "t1.mkv"] {
        let bytes = |d: &std::path::Path| std::fs::read(d.join(t)).unwrap();
        assert!(bytes(got.path()) == bytes(want.path()), "{t}");
    }
}

// A stopped rip's never-read sectors are zeros: no whole-disc output may pass them on.
#[test]
fn a_whole_disc_run_from_a_stopped_image_is_refused() {
    use crate::SectorStatus::{NonTried, NonTrimmed, Unreadable};
    let fx = bd_image(&[Some(K1)], 1);
    let dir = tempfile::tempdir().unwrap();
    let src = fx.write(dir.path(), "src.iso");
    let at = u64::from(fx.clip(0).0 + 3) * 2048;
    for (n, status) in [NonTried, NonTrimmed, Unreadable].into_iter().enumerate() {
        swept_sidecar(&fx.disc, &src, None);
        let path = crate::mapfile_path_for(&src);
        let mut map = crate::Mapfile::load(&path).unwrap();
        map.record(at, 2048, status).unwrap();
        map.flush().unwrap();
        for (scheme, out) in [
            ("dir", dir.path().join(format!("{n}-tree"))),
            ("iso", dir.path().join(format!("{n}.iso"))),
        ] {
            let p = plan(
                &format!("iso://{}", src.display()),
                &format!("{scheme}://{}", out.display()),
            );
            let f = factory(&[(Answer::Keydb, &[K1])], &Calls::default());
            let r = run_with(&p, with(f), &crate::NoopSink);
            if status == NonTried {
                assert!(
                    matches!(r, Err(libfreemkv::Error::ImageScoped { .. })),
                    "{scheme}: {r:?}"
                );
                assert!(!out.exists(), "{scheme}: nothing is written");
            } else {
                r.expect("recorded damage does not refuse the image");
            }
        }
    }
}

// Presses Stop at the first read.
struct StopAtRead(Drive, libfreemkv::Halt);
impl libfreemkv::SectorSource for StopAtRead {
    fn capacity_sectors(&self) -> u32 {
        libfreemkv::SectorSource::capacity_sectors(&self.0)
    }
    fn read_sectors(
        &mut self,
        lba: u32,
        count: u16,
        buf: &mut [u8],
        recovery: bool,
    ) -> libfreemkv::Result<usize> {
        self.1.cancel();
        libfreemkv::SectorSource::read_sectors(&mut self.0, lba, count, buf, recovery)
    }
}

// A stopped sweep, and a stopped patch pass over what an earlier one left.
#[test]
fn a_stopped_scoped_pass_does_not_read_its_mapfile_back() {
    use crate::multipass::TITLES_READS;
    let fx = bd_image(&[Some(K1)], 1);
    let (at, _) = fx.clip(0);
    let staged = [fx.clip(0)];
    for patching in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("o.iso");
        let job = crate::Job {
            raw: true,
            ..crate::Job::new("disc://", dst.display().to_string())
        };
        let mut drive = Drive::new(&fx.img.image);
        let pass = |reader: &mut dyn libfreemkv::SectorSource, op: &libfreemkv::Halt| {
            let eh = crate::EngineHalt::new(op, None);
            let sink = crate::NoopSink;
            scoped_pass(&fx.disc, reader, &dst, &job, true, &staged, &sink, &eh).expect("a pass")
        };
        if patching {
            drive.set(Damage::Range(at + 3, at + 4));
            let first = pass(&mut drive, &libfreemkv::Halt::new());
            assert!(first.bytes_pending > 0, "{first:?}");
        }
        let op = libfreemkv::Halt::new();
        let before = TITLES_READS.with(|n| n.get());
        let copy = pass(&mut StopAtRead(drive.clone(), op.clone()), &op);
        assert!(copy.halted && !copy.complete, "{patching}: {copy:?}");
        assert_eq!(TITLES_READS.with(|n| n.get()), before, "{patching}");
    }
}

// A drive whose retry pass finds the output hung.
struct HungAtPatch {
    drive: Drive,
    patching: bool,
}
impl libfreemkv::SectorSource for HungAtPatch {
    fn capacity_sectors(&self) -> u32 {
        libfreemkv::SectorSource::capacity_sectors(&self.drive)
    }
    fn read_sectors(
        &mut self,
        lba: u32,
        count: u16,
        buf: &mut [u8],
        recovery: bool,
    ) -> libfreemkv::Result<usize> {
        if self.patching {
            return Err(libfreemkv::Error::PipelineJoinTimeout);
        }
        libfreemkv::SectorSource::read_sectors(&mut self.drive, lba, count, buf, recovery)
    }
}
impl crate::PassHost for HungAtPatch {
    fn reader(&mut self) -> &mut dyn libfreemkv::SectorSource {
        self
    }
    fn before_patch(&mut self, _pass: u32) {
        self.patching = true;
    }
}

// Nothing at a hung output's path is touched again: its lock is let go, not deleted.
#[test]
fn a_hung_outputs_lock_is_not_deleted() {
    let fx = bd_image(&[Some(K1)], 1);
    let (at, _) = fx.clip(0);
    let dir = tempfile::tempdir().unwrap();
    let dst = dir.path().join("o.iso");
    let drive = Drive::new(&fx.img.image);
    drive.set(Damage::Range(at + 3, at + 4));
    let mut host = HungAtPatch {
        drive,
        patching: false,
    };
    let p = Plan {
        raw: true,
        ..plan("disc://", &format!("iso://{}", dst.display()))
    };
    let run = RunWith {
        held: Some(Held::Host {
            disc: &fx.disc,
            host: &mut host,
        }),
        passes: Some(crate::MultipassOpts {
            max_passes: 2,
            is_iso_output: true,
            on_patch_failure: crate::OnPatchFailure::Finish,
            ..Default::default()
        }),
        ..RunWith::default()
    };
    run_with(&p, run, &crate::NoopSink).expect("a result");
    assert!(host.patching, "no retry pass ran");
    assert!(libfreemkv::io::artifact_lock::lock_path(&dst).exists());
}

// A default language that no track of the title has, or that is no language, is said.
#[test]
fn a_title_run_reports_a_default_language_no_track_has() {
    use crate::test_fixtures::{add_german_audio, resolve};
    let fx = bd_image(&[Some(K1)], 1);
    let keydb = [(Answer::Keydb, &[K1][..])];
    let scope = libfreemkv::keys::KeyScope::Titles(vec![0]);
    let keys = resolve(&fx, scope, &keydb, &Calls::default()).unwrap();
    let mut scanned = libfreemkv::ScannedTitle::of(&fx.disc, 0).unwrap();
    add_german_audio(&mut scanned.title);
    let dir = tempfile::tempdir().unwrap();
    let cases = [("Germn", true), ("French", true), ("German", false)];
    for (n, (asked, warns)) in cases.into_iter().enumerate() {
        let out = dir.path().join(format!("{n}.mkv"));
        let p = plan("disc://", &format!("mkv://{}", out.display()));
        let with = RunWith {
            keys: Some(keys.clone()),
            held: Some(Held::Title {
                reader: Box::new(fx.source()),
                title: Box::new(scanned.clone()),
            }),
            title: TitleOptions {
                batch_sectors: 60,
                default_audio_language: Some(asked.to_string()),
                ..TitleOptions::default()
            },
            ..RunWith::default()
        };
        let sink = Recorder::default();
        run_with(&p, with, &sink).expect("muxes");
        let lines = sink.lines(crate::Level::Warn);
        let said = lines.iter().any(|l| l.contains(asked));
        assert_eq!(said, warns, "{asked}: {lines:?}");
    }
}

// A folder found already there is used only if it is a real one, made private first.
#[cfg(unix)]
#[test]
fn a_null_map_is_never_kept_in_a_folder_others_can_change() {
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;
    let dir = tempfile::tempdir().unwrap();
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let folder = |name: &str, bits: u32| {
        let f = dir.path().join(name);
        std::fs::create_dir(&f).unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(bits)).unwrap();
        std::fs::write(f.join("x.mapfile"), b"old").unwrap();
        f
    };

    let real = folder("real", 0o700);
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let err = fresh_null_map(&link.join("x.mapfile")).unwrap_err();
    assert!(
        std::io::Error::from(err).kind() == std::io::ErrorKind::PermissionDenied,
        "a link is refused"
    );
    assert!(real.join("x.mapfile").exists());

    let open = folder("open", 0o777);
    fresh_null_map(&open.join("x.mapfile")).unwrap();
    assert_eq!(mode(&open), 0o700);

    let own = folder("own", 0o700);
    fresh_null_map(&own.join("x.mapfile")).unwrap();
    assert!(!own.join("x.mapfile").exists());

    let missing = dir.path().join("missing");
    fresh_null_map(&missing.join("x.mapfile")).unwrap();
    assert_eq!(mode(&missing), 0o700);
}

// Only a main audio track that is kept can be the asked default.
#[test]
fn a_default_language_only_a_side_track_has_is_reported() {
    use crate::test_fixtures::{AUDIO_PID, add_german_audio};
    use libfreemkv::{LabelPurpose, PidFilter, Stream, StreamSelection};
    let fx = bd_image(&[Some(K1)], 1);
    let mut plain = fx.disc.titles[0].clone();
    add_german_audio(&mut plain);
    let german = |change: &dyn Fn(&mut libfreemkv::AudioStream)| {
        let mut title = plain.clone();
        for stream in &mut title.streams {
            if let Stream::Audio(a) = stream
                && a.pid == AUDIO_PID + 1
            {
                change(a);
            }
        }
        title
    };
    let warnings = |asked: Option<&str>, title: &libfreemkv::DiscTitle, kept: &StreamSelection| {
        let sink = Recorder::default();
        warn_default_language(asked, title, kept, &sink);
        sink.lines(crate::Level::Warn)
    };
    let all = StreamSelection::default();
    let english = StreamSelection {
        audio: PidFilter::Only(vec![AUDIO_PID]),
        ..StreamSelection::default()
    };

    assert!(warnings(Some("German"), &plain, &all).is_empty());
    for (title, kept) in [
        (german(&|a| a.secondary = true), &all),
        (german(&|a| a.purpose = LabelPurpose::Commentary), &all),
        (plain.clone(), &english),
    ] {
        let said = warnings(Some("German"), &title, kept);
        assert!(said.len() == 1 && said[0].contains("German"), "{said:?}");
    }
    let private = german(&|a| a.language = "qaa".into());
    assert!(warnings(Some("QAA"), &private, &all).is_empty());
    let silent = libfreemkv::DiscTitle::empty();
    assert!(warnings(Some("German"), &silent, &all).is_empty());
    for asked in [None, Some(""), Some("und")] {
        assert!(warnings(asked, &plain, &all).is_empty(), "{asked:?}");
    }
}

#[cfg(unix)]
#[test]
fn a_mount_without_modes_does_not_fail_the_null_test() {
    use std::io::{Error, ErrorKind};
    let errors = || -> [Error; 3] {
        [
            ErrorKind::PermissionDenied.into(),
            ErrorKind::Unsupported.into(),
            Error::from_raw_os_error(95),
        ]
    };
    for e in errors() {
        let case = format!("{e:?}");
        assert!(chmod_failed(e, true).is_ok(), "{case}");
    }
    for e in errors() {
        let case = format!("{e:?}");
        assert!(chmod_failed(e, false).is_err(), "{case}");
    }
}

// The mapfile stops loading once the image is open: what the open read still refuses a title
// never read, and with no sidecar then, the run says it could not check.
#[test]
fn a_keyed_title_run_judges_a_lost_mapfile_as_opened() {
    use crate::image::scan_hook::{self, At};
    let fx = bd_image(&[Some(K1)], 1);
    for swept in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let iso = fx.write(dir.path(), "src.iso");
        let sidecar = crate::mapfile_path_for(&iso);
        if swept {
            swept_sidecar(&fx.disc, &iso, None);
            let mut map = crate::Mapfile::load(&sidecar).unwrap();
            let pos = u64::from(fx.clip(0).0) * 2048;
            map.record(pos, 2048, crate::SectorStatus::NonTried)
                .unwrap();
            map.flush().unwrap();
        }
        scan_hook::set(move |at| {
            if at == At::Done {
                std::fs::write(&sidecar, "not a mapfile\n").unwrap();
            }
        });
        let out = dir.path().join("o.mkv");
        let p = Plan {
            titles: crate::Selection::Titles(vec![0]),
            ..plan(
                &format!("iso://{}", iso.display()),
                &format!("mkv://{}", out.display()),
            )
        };
        let f = factory(&[(Answer::Keydb, &[K1])], &Calls::default());
        let sink = Recorder::default();
        let r = run_with(&p, with(f), &sink);
        scan_hook::clear();
        if swept {
            assert!(
                matches!(r, Err(libfreemkv::Error::ImageScoped { .. })),
                "{}",
                verdict(r)
            );
        } else {
            assert_eq!(verdict(r), "ok");
            let said = sink.lines(crate::Level::Warn);
            assert!(
                said.iter().any(|l| l.contains("mapfile cannot be read")),
                "{said:?}"
            );
        }
    }
}

// An image that cannot be measured is named as such, its mapfile not blamed: in a run that
// opens nothing, and after the open, whether or not the mapfile still loads.
#[cfg(unix)]
#[test]
fn an_image_that_cannot_be_measured_is_not_called_a_bad_mapfile() {
    use crate::image::scan_hook::{self, At};
    let fx = bd_image(&[Some(K1)], 1);
    for (raw, map_lost) in [(true, false), (false, false), (false, true)] {
        let dir = tempfile::tempdir().unwrap();
        let iso = fx.write(dir.path(), "src.iso");
        swept_sidecar(&fx.disc, &iso, None);
        let image = iso.clone();
        let lose = move || {
            std::fs::remove_file(&image).unwrap();
            std::os::unix::fs::symlink(&image, &image).unwrap();
            if map_lost {
                std::fs::write(crate::mapfile_path_for(&image), "not a mapfile\n").unwrap();
            }
        };
        if raw {
            lose();
        } else {
            scan_hook::set(move |at| {
                if at == At::Done {
                    lose();
                }
            });
        }
        let scheme = if raw { "m2ts" } else { "mkv" };
        let out = dir.path().join(format!("o.{scheme}"));
        let p = Plan {
            titles: Selection::Titles(vec![0]),
            raw,
            ..plan(
                &format!("iso://{}", iso.display()),
                &format!("{scheme}://{}", out.display()),
            )
        };
        let sink = Recorder::default();
        let f = factory(&[(Answer::Keydb, &[K1])], &Calls::default());
        // The mux itself then fails: only what was said first matters here.
        let _ = run_with(&p, with(f), &sink);
        scan_hook::clear();
        let said = sink.lines(crate::Level::Warn);
        let case = format!("raw {raw}, map lost {map_lost}: {said:?}");
        assert!(
            said.iter()
                .any(|l| l.contains("image's length cannot be read")),
            "{case}"
        );
        assert!(
            !said.iter().any(|l| l.contains("mapfile cannot be read")),
            "{case}"
        );
    }
}
