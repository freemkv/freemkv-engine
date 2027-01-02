use super::*;
use crate::sink::{Event, NoopSink, Progress};
use crate::test_fixtures::{StopWhen, audio_title, clip_title, disc_of};
use crate::{Job, SelectionReviewReason};
use libfreemkv::disc::{ContentSegment, Extent};
use libfreemkv::{ContentFormat, DiscTitle};
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

// ── Which titles a selection names ──

fn select(titles: &[DiscTitle], selection: &Selection, audio: &StreamFilter) -> Vec<usize> {
    resolve_selection(&disc_of(titles.to_vec()), selection, audio, None).unwrap()
}

fn langs(langs: &[&str]) -> StreamFilter {
    StreamFilter::Langs(langs.iter().map(|l| l.to_string()).collect())
}

/// Titles of these runtimes, in seconds.
fn lasting(secs: &[f64]) -> Vec<DiscTitle> {
    let title = |&duration_secs: &f64| DiscTitle {
        duration_secs,
        ..DiscTitle::empty()
    };
    secs.iter().map(title).collect()
}

/// `t` after `edit`, its content recorded as the scanner of its format does.
fn edited(mut t: DiscTitle, edit: impl FnOnce(&mut DiscTitle)) -> DiscTitle {
    edit(&mut t);
    t.selection_evidence.segments = match t.content_format {
        ContentFormat::DvdPs => ContentSegment::from_cell_extents(&t.extents),
        _ => ContentSegment::from_clips(&t.clips),
    };
    t
}

/// A DVD title of 1000 sectors from `start`.
fn dvd(lang: &str, start: u32) -> DiscTitle {
    edited(audio_title(&[(start, 1000)], lang), |t| {
        t.content_format = ContentFormat::DvdPs;
    })
}

/// A Blu-ray title of one clip, from second `start` to `end` of it.
fn clipped(lang: &str, start: u32, end: u32) -> DiscTitle {
    let title = clip_title(0, "00001", f64::from(end - start), lang);
    edited(title, |t| {
        t.content_format = ContentFormat::BdTs;
        t.extents = dvd(lang, 1000).extents;
        t.clips[0].in_time = start * 45_000;
        t.clips[0].out_time = end * 45_000;
    })
}

/// `titles` under a menu that names each as an episode.
fn authored(mut titles: Vec<DiscTitle>) -> Vec<DiscTitle> {
    let members = (0..titles.len()).collect::<Vec<_>>();
    crate::test_fixtures::authored_episodes(&mut titles, &members);
    titles
}

/// Which of `titles` are episodes of their own: the others present one of these again.
fn distinct(titles: &[DiscTitle]) -> Vec<usize> {
    let titles = authored(titles.to_vec());
    crate::SelectionModel::from_titles(&titles)
        .select(&Selection::Episodes, &StreamFilter::All, None)
        .unwrap_or_default()
}

// The longest of equals is the first: the later ones are decoys. A runtime that is no number
// never wins, not even as the first title, which no later one is greater than. An index counts
// once, or the count of written titles would not match the disk.
#[test]
fn a_selection_picks_by_place_runtime_or_index() {
    let nan = f64::NAN;
    let longest = Selection::Longest;
    for (case, secs, selection, want) in [
        (
            "the main movie is title 0",
            &[60.0, 120.0][..],
            Selection::MainMovie,
            &[0][..],
        ),
        ("all", &[60.0, 120.0, 180.0], Selection::All, &[0, 1, 2]),
        ("longest", &[60.0, 240.0, 180.0], longest.clone(), &[1]),
        (
            "the first of the longest",
            &[60.0, 7200.0, 180.0, 7200.0, 7200.0],
            longest.clone(),
            &[1],
        ),
        ("a leading NaN", &[nan, 120.0, 180.0], longest.clone(), &[2]),
        ("a trailing NaN", &[60.0, 120.0, nan], longest.clone(), &[1]),
        ("only NaN", &[nan, nan], longest.clone(), &[]),
        ("an empty disc", &[], longest, &[]),
        (
            "one past the end",
            &[60.0; 3],
            Selection::Titles(vec![3]),
            &[],
        ),
        (
            "the last and one past",
            &[60.0; 3],
            Selection::Titles(vec![2, 3]),
            &[2],
        ),
        (
            "far out of range",
            &[60.0; 2],
            Selection::Titles(vec![0, 9]),
            &[0],
        ),
        (
            "repeated, in the order first named",
            &[60.0; 4],
            Selection::Titles(vec![2, 0, 2, 1, 0]),
            &[2, 0, 1],
        ),
        (
            "repeated and out of range",
            &[60.0; 4],
            Selection::Titles(vec![9, 3, 9, 3]),
            &[3],
        ),
        ("none named", &[60.0; 3], Selection::Titles(vec![]), &[]),
    ] {
        let got = select(&lasting(secs), &selection, &StreamFilter::All);
        assert_eq!(got, want, "{case}");
    }
}

#[test]
fn a_main_movie_follows_the_language_only_to_the_same_program() {
    for (case, german, audio, want) in [
        ("the same program in German", 1000, langs(&["deu"]), 1),
        ("no language asked for", 1000, StreamFilter::All, 0),
        ("another program in German", 9000, langs(&["deu"]), 0),
    ] {
        let titles = [dvd("eng", 1000), dvd("deu", german)];
        let got = select(&titles, &Selection::MainMovie, &audio);
        assert_eq!(got, [want], "{case}");
    }
    // Another part of the clip, or more of it, is another program.
    let eng = clipped("eng", 0, 1200);
    assert_eq!(distinct(&[eng.clone(), clipped("deu", 1200, 2520)]), [0, 1]);
    for start in [1200, 0] {
        let titles = [eng.clone(), clipped("deu", start, 2520)];
        let got = select(&titles, &Selection::MainMovie, &langs(&["de"]));
        assert_eq!(got, [0], "from {start}");
    }
}

#[test]
fn regression_missing_or_invalid_identity_never_equates_presentations() {
    type Edit = fn(&mut DiscTitle);
    let shapes: [(&str, Edit); 5] = [
        ("no clip and no extent", |t| {
            t.clips.clear();
            t.extents.clear();
        }),
        ("no clip", |t| t.clips.clear()),
        ("a clip without a name", |t| t.clips[0].clip_id = "".into()),
        ("an empty clip", |t| {
            t.clips[0].out_time = t.clips[0].in_time;
        }),
        ("an empty cell", |t| {
            t.clips.clear();
            t.content_format = ContentFormat::DvdPs;
            t.extents[0].sector_count = 0;
        }),
    ];
    for (shape, edit) in shapes {
        let eng = edited(clipped("eng", 0, 1200), edit);
        let deu = DiscTitle {
            streams: dvd("deu", 1000).streams,
            ..eng.clone()
        };
        let titles = [eng, deu];
        assert_eq!(distinct(&titles), [0, 1], "{shape}");
        let got = select(&titles, &Selection::MainMovie, &langs(&["de"]));
        assert_eq!(got, [0], "{shape}");
    }
}

#[test]
fn regression_episodes_choose_audio_before_dedup_in_either_disc_order() {
    let blu_ray = ["eng", "deu"].map(|lang| clipped(lang, 0, 2880));
    let mut dvd = blu_ray.clone().map(|t| {
        edited(t, |t| {
            t.clips.clear();
            t.content_format = ContentFormat::DvdPs;
            t.extents.push(Extent {
                start_lba: 9000,
                sector_count: 100,
            });
        })
    });
    dvd[1].duration_secs = 2760.0;
    for (format, [eng, deu]) in [("Blu-ray", blu_ray), ("DVD", dvd)] {
        for (german, titles) in [(1, vec![eng.clone(), deu.clone()]), (0, vec![deu, eng])] {
            let titles = authored(titles);
            let disc = libfreemkv::Disc {
                format: libfreemkv::DiscFormat::BluRay,
                titles: titles.clone(),
                ..crate::test_fixtures::blank_disc(1)
            };
            for (audio, want, ready) in [
                (langs(&["German"]), german, Some(true)),
                (langs(&["jpn"]), 0, Some(false)),
                (StreamFilter::All, 0, None),
                (StreamFilter::None, 0, None),
            ] {
                let case = format!("{format}, German is {german}: {audio:?}");
                let mut job = Job::new("disc://", "mkv://out");
                job.selection = Selection::Episodes;
                job.streams.audio = audio;
                let got = select(&titles, &job.selection, &job.streams.audio);
                assert_eq!(got, [want], "{case}");
                let preflight = crate::preflight(&disc, &job);
                match ready {
                    Some(true) => assert_eq!(preflight, crate::Preflight::Ready, "{case}"),
                    Some(false) => {
                        assert!(matches!(preflight, crate::Preflight::Blocked(_)), "{case}");
                    }
                    None => {}
                }
            }
        }
    }
}

#[test]
fn regression_audio_ranking_prefers_language_coverage_not_duplicate_tracks() {
    let eng = clipped("eng", 0, 1200);
    let plus = |more: &DiscTitle| {
        let mut t = eng.clone();
        t.streams.extend(more.streams.clone());
        t
    };
    let (twice, both) = (plus(&eng), plus(&clipped("deu", 0, 1200)));
    let titles = authored(vec![twice, both, eng.clone()]);
    let audio = langs(&["en", "eng", "de"]);
    for selection in [Selection::MainMovie, Selection::Episodes] {
        assert_eq!(select(&titles, &selection, &audio), [1], "{selection:?}");
    }
    // The language does not move a selection that names its titles.
    for selection in [
        Selection::Titles(vec![2, 0]),
        Selection::All,
        Selection::Longest,
    ] {
        let any = select(&titles, &selection, &StreamFilter::All);
        assert_eq!(select(&titles, &selection, &audio), any, "{selection:?}");
    }
}

// The same cells in another order are another presentation, the same cells in the same order
// are one. (Extents that are not cells map to no segments in libfreemkv.)
#[test]
fn regression_dvd_cell_order_is_identity() {
    let two_cells = edited(dvd("eng", 1000), |t| {
        t.extents.push(Extent {
            start_lba: 9000,
            sector_count: 100,
        });
    });
    let reversed = edited(two_cells.clone(), |t| t.extents.reverse());
    let titles = [two_cells.clone(), reversed, two_cells];
    assert_eq!(distinct(&titles), [0, 1]);
}

#[test]
fn regression_six_playlists_preserve_three_episodes_and_distinct_decoys() {
    let mut titles = Vec::new();
    for program in ["episode-a", "episode-b", "episode-c"] {
        for lang in ["eng", "deu"] {
            titles.push(edited(clipped(lang, 30, 1230), |t| {
                t.clips[0].clip_id = program.into();
                let mut intro = t.clips[0].clone();
                intro.clip_id = "shared-intro".into();
                intro.in_time = 0;
                intro.out_time = 30 * 45_000;
                t.clips.insert(0, intro);
            }));
        }
    }
    let mut titles = authored(titles);
    let audio = langs(&["de"]);
    assert_eq!(distinct(&titles), [0, 2, 4]);
    assert_eq!(select(&titles, &Selection::Episodes, &audio), [1, 3, 5]);
    let reordered = edited(titles[1].clone(), |t| t.clips.reverse());
    let shifted = edited(titles[1].clone(), |t| t.clips[1].in_time += 1);
    titles.extend([reordered, shifted]);
    // The menu does not name the added titles: hold for review.
    let disc = disc_of(titles);
    let review = resolve_selection(&disc, &Selection::Episodes, &audio, None).unwrap_err();
    assert_eq!(review.candidates, [1, 3, 5, 6, 7]);
}

#[test]
fn regression_identity_ignores_runtime_and_size_when_authored_intervals_match() {
    for (format, title) in [
        ("DVD", dvd("eng", 1000)),
        ("Blu-ray", clipped("eng", 0, 1200)),
    ] {
        let mut longer = title.clone();
        longer.duration_secs += 120.0;
        longer.size_bytes += 10_000;
        assert_eq!(distinct(&[title, longer]), [0], "{format}");
    }
}

// A selection that needs review is an Err carrying its reason and candidates, never an empty
// list a caller would read as "nothing selected".
#[test]
fn a_selection_needing_review_is_an_error_with_its_candidates() {
    let branch = crate::test_fixtures::branch_titles();
    for (audio, want) in [(StreamFilter::All, 0), (langs(&["de"]), 1)] {
        assert_eq!(select(&branch, &Selection::MainMovie, &audio), [want]);
    }
    let disc = disc_of(lasting(&[60.0, 120.0, 180.0]));
    let review =
        resolve_selection(&disc, &Selection::Episodes, &StreamFilter::All, None).unwrap_err();
    assert_eq!(review.reason, SelectionReviewReason::MissingEpisodeRoster);
    assert_eq!(review.candidates, [0, 1, 2]);
    assert_eq!(
        libfreemkv::Error::from(review).to_string(),
        "E9086: missing-episode-roster"
    );
}

// ── The loop over the titles ──

// A title the loop may skip, per `is_skippable_title_stub`.
fn stub() -> std::io::Error {
    libfreemkv::Error::MkvInvalid.into()
}
fn hard() -> std::io::Error {
    libfreemkv::Error::IoError {
        source: std::io::Error::other("boom"),
    }
    .into()
}
fn disk_full() -> std::io::Error {
    libfreemkv::Error::IoError {
        source: std::io::ErrorKind::StorageFull.into(),
    }
    .into()
}
fn no_disc_key() -> std::io::Error {
    libfreemkv::Error::NoDiscKey {
        disc_hash: "deadbeef".into(),
    }
    .into()
}
fn halted() -> std::io::Error {
    libfreemkv::Error::Halted.into()
}

/// A front end that keeps every line it is given.
#[derive(Default)]
struct Lines(Mutex<Vec<(Level, String)>>);
impl Sink for Lines {
    fn log(&self, level: Level, msg: &str) {
        self.0.lock().unwrap().push((level, msg.to_string()));
    }
}

// Only a stub on a bonus title of a rip that named no titles is skipped. A lone title is the
// rip, and a named one is what the user asked for. A missing disc key fails every title alike.
#[test]
fn a_failed_title_ends_the_rip_unless_it_is_a_bonus_stub() {
    type Fails = fn() -> std::io::Error;
    type Ends = fn(usize, &std::io::Error) -> RipOutcome;
    let all: Vec<usize> = (0..54).collect();
    let skipped: Ends = |_, _| RipOutcome::Ok { titles_written: 2 };
    let fatal: Ends = RipOutcome::failed;
    for (case, indices, named, at, error, want, muxed) in [
        (
            "a bonus stub",
            &[0, 1, 2][..],
            false,
            1,
            stub as Fails,
            skipped,
            3,
        ),
        (
            "a stub for the feature",
            &[0, 1, 2],
            false,
            0,
            stub,
            fatal,
            1,
        ),
        ("a lone stub", &[3], false, 3, stub, fatal, 1),
        ("a named stub", &[1], true, 1, stub, fatal, 1),
        ("a named stub of several", &[1, 2], true, 1, stub, fatal, 1),
        (
            "a bonus title that fails hard",
            &[0, 1, 2],
            false,
            1,
            hard,
            fatal,
            2,
        ),
        (
            "no key for the disc",
            &all,
            false,
            0,
            no_disc_key,
            |_, _| RipOutcome::NoKey,
            1,
        ),
        (
            "a stop",
            &[0, 1, 2],
            false,
            0,
            halted,
            |_, _| RipOutcome::Halted,
            1,
        ),
    ] {
        let mut seen = Vec::new();
        let outcome = run_titles(indices, named, &NoopSink, |i| {
            seen.push(i);
            if i == at { Err(error()) } else { Ok(()) }
        });
        assert_eq!(outcome, want(at, &error()), "{case}");
        assert_eq!(seen, indices[..muxed], "{case}");
    }
    let bonus_stub = |named| decide_title(&TitleResult::SkippableStub, false, true, named);
    assert_eq!(bonus_stub(true), TitleAction::StopFatal);
    assert_eq!(bonus_stub(false), TitleAction::Skip);
}

// A coded failure is told by its code, one passed through from the OS only by its kind.
#[test]
fn the_failure_cause_says_which_failure_it_was() {
    let cause = |e: fn() -> std::io::Error| match run_titles(&[0], false, &NoopSink, |_| Err(e())) {
        RipOutcome::Failed { code, kind, .. } => (code, kind),
        other => panic!("expected Failed, got {other:?}"),
    };
    assert_eq!(cause(stub).0, Some(libfreemkv::error::E_MKV_INVALID));
    assert_eq!(cause(disk_full), (None, std::io::ErrorKind::StorageFull));
}

#[test]
fn error_data_is_the_text_after_the_code() {
    for (text, data) in [("E7022: abcdef", "abcdef"), ("E7022", ""), ("plain", "")] {
        assert_eq!(error_data(&std::io::Error::other(text)), data, "{text}");
    }
}

// A failed episode is dropped and the rest delivered; when every one fails the rip failed
// (never an `Ok` that wrote nothing), with the last failure's detail.
#[test]
fn episodes_that_all_fail_are_a_failed_rip() {
    let fails = |_: usize| {
        Err(TitleError {
            result: TitleResult::Failed,
            error: std::io::Error::other("disk full"),
        })
    };
    let out = run_episodes(&[1, 2], &NoopSink, fails);
    assert!(
        matches!(out, RipOutcome::Failed { title_index: 2, .. }),
        "{out:?}"
    );
    let some = run_episodes(&[1, 2], &NoopSink, |i| match i {
        1 => fails(i),
        _ => Ok(()),
    });
    assert_eq!(some, RipOutcome::Ok { titles_written: 1 });
}

// Nothing failed, so it is `Ok`, but the user has to be told.
#[test]
fn a_rip_that_writes_nothing_says_so_rather_than_returning_a_silent_ok() {
    for (case, indices) in [("no title selected", &[][..]), ("only stubs", &[1, 2])] {
        let sink = Lines::default();
        let outcome = run_titles(indices, false, &sink, |_| Err(stub()));
        assert_eq!(outcome, RipOutcome::Ok { titles_written: 0 }, "{case}");
        let lines = sink.0.into_inner().unwrap();
        let errors = lines.iter().filter(|l| l.0 == Level::Error).count();
        assert_eq!(errors, 1, "{case}: {lines:?}");
    }
}

#[test]
fn a_skipped_title_says_whether_it_was_empty() {
    #[derive(Default)]
    struct Skips(Mutex<Vec<(usize, bool)>>);
    impl Sink for Skips {
        fn event(&self, e: &Event<'_>) {
            if let Event::TitleSkipped { idx, empty } = e {
                self.0.lock().unwrap().push((*idx, *empty));
            }
        }
    }
    let skips = Skips::default();
    let skippable = |error| {
        Err(TitleError {
            result: TitleResult::SkippableStub,
            error,
        })
    };
    let outcome = run_titles_with(&[0, 1, 2], false, &skips, |idx| match idx {
        1 => skippable(stub()),
        2 => skippable(hard()),
        _ => Ok(()),
    });
    assert_eq!(outcome, RipOutcome::Ok { titles_written: 1 });
    assert_eq!(*skips.0.lock().unwrap(), [(1, true), (2, false)]);
}

#[test]
fn should_cancel_between_titles_stops_the_rip() {
    let muxed = AtomicUsize::new(0);
    let sink = StopWhen(|| muxed.load(Ordering::Relaxed) >= 1);
    let outcome = run_titles(&[0, 1, 2], false, &sink, |_| {
        muxed.fetch_add(1, Ordering::Relaxed);
        Ok(())
    });
    assert_eq!(outcome, RipOutcome::Halted);
    assert_eq!(muxed.load(Ordering::Relaxed), 1);
}

// ── What the log says ──

// N9: disc-controlled text (a playlist name, an error's data) reaches `Sink::log` with its
// control characters escaped, so it cannot inject lines or terminal escapes.
#[test]
fn disc_text_in_a_log_line_has_no_control_characters() {
    let evil = "x\u{1b}[2J\nE0000 forged line\r";
    let sink = Lines::default();
    run_titles(&[0], false, &sink, |_| Err(std::io::Error::other(evil)));
    assert!(!sink.0.lock().unwrap().is_empty());
    log_mux_start(&sink, evil, "mkv:///o.mkv", 0);
    sink.log(
        Level::Info,
        &iso_mux_line(std::path::Path::new("/r/d.iso"), evil),
    );
    for (_, line) in sink.0.into_inner().unwrap() {
        assert!(!line.chars().any(char::is_control), "{line:?}");
        assert!(line.contains("forged line"), "{line:?}");
    }
}

#[test]
fn log_safe_escapes_line_separators_and_direction_marks() {
    for c in [
        '\u{061C}', '\u{200E}', '\u{200F}', '\u{2028}', '\u{2029}', '\u{202A}', '\u{202E}',
        '\u{2066}', '\u{2069}',
    ] {
        let want = format!("a{}b", c.escape_default());
        assert_eq!(log_safe(&format!("a{c}b")), want);
    }
    assert_eq!(log_safe("é千"), "é千");
}

// Each unit starts at a PRODUCT of 1024s (the sizes between two of them show it), and a value
// that would round to 1024 of a unit reads in the next one.
#[test]
fn human_bytes_picks_the_unit_at_each_threshold() {
    const K: u64 = 1024;
    for (bytes, want) in [
        (0, "0 B"),
        (1023, "1023 B"),
        (K, "1 KB"),
        (4 * K, "4 KB"),
        (1_048_000, "1023 KB"),
        (K * K - 1, "1 MB"),
        (K * K, "1 MB"),
        (2 * K * K, "2 MB"),
        (1023 * K * K, "1023 MB"),
        (K * K * K - 1, "1.0 GB"),
        (K * K * K, "1.0 GB"),
        (55_460_235_264, "51.7 GB"),
    ] {
        assert_eq!(human_bytes(bytes), want, "{bytes}");
    }
}

// An unknown size (a URL source the run never scanned) is left out, not logged as "~0 B".
#[test]
fn mux_start_line_omits_an_unknown_size() {
    assert_eq!(size_hint(0), "");
    assert_eq!(size_hint(55_460_235_264), " (~51.7 GB)");
}

// ── Opening the disc ──
//
// The scan needs a live drive, so what these cannot run they read in the source.

/// The source of one function of `mux.rs`, from `name` to its end.
fn source_of(name: &str) -> String {
    let src = include_str!("mux.rs").replace("\r\n", "\n");
    let (_, rest) = src.split_once(name).expect("definition present");
    rest[..rest.find("\n}\n").unwrap()].to_string()
}

// The host certs are the only input to the AACS handshake: without them it authenticates as
// no-one.
#[test]
fn build_keyspec_forwards_the_caller_credentials() {
    assert!(build_keyspec(None).credentials.is_none());
    let creds = libfreemkv::DriveCredentials {
        host_certs: Vec::new(),
    };
    assert!(build_keyspec(Some(creds)).credentials.is_some());
}

#[test]
fn scan_options_carry_raw_copy_and_the_open_token() {
    let halt = libfreemkv::Halt::new();
    assert!(scan_options(true, &halt).raw_copy);
    let opts = scan_options(false, &halt);
    assert!(!opts.raw_copy);
    let carried = opts.halt.expect("the token is carried");
    assert!(!carried.is_cancelled());
    halt.cancel();
    assert!(carried.is_cancelled(), "it is the same token, not a copy");
}

/// `open_scan` (KU §3.2): the raw drive bring-up, no key call; signature pinned.
#[test]
fn open_scan_signature() {
    use libfreemkv::halt::Liveness;
    use libfreemkv::{DeviceTarget, DiscSession, DriveCredentials, Error, Halt, KeySource};
    type Opened = Result<DiscSession, Error>;
    type With<K> = fn(DeviceTarget, K, bool, &Halt, &Liveness) -> Opened;
    let _: fn(DeviceTarget, Option<DriveCredentials>, bool) -> Opened = open_scan;
    let _: With<Option<DriveCredentials>> = open_scan_with;
    let _: With<Vec<Box<dyn KeySource>>> = open_scan_from;
}

// ET9 `open_scan_with_locks_tray_after_scan` — stop design v5 §4.2: "KU's `open_scan`
// (which replaces `open_scan_resolve*`, `raw_copy` preserved) locks the tray after the
// scan"; §5.4: "a Stop during the scan leaves the tray unlocked".
#[test]
fn open_scan_with_locks_tray_after_scan() {
    for stopped in [true, false] {
        let steps = std::cell::RefCell::new(Vec::new());
        let scan = |_: &mut ()| {
            steps.borrow_mut().push("scan");
            if stopped {
                return Err(libfreemkv::Error::Halted);
            }
            Ok(())
        };
        let done = scan_then_lock((), scan, |_| steps.borrow_mut().push("lock"));
        if stopped {
            assert!(matches!(done, Err(libfreemkv::Error::Halted)));
            assert_eq!(*steps.borrow(), ["scan"]);
        } else {
            assert!(done.is_ok());
            assert_eq!(*steps.borrow(), ["scan", "lock"]);
        }
    }
    let spec = source_of("fn open_scan_spec(");
    assert!(spec.contains("scan_then_lock(") && !spec.contains("session.lock_tray()"));
}

// Stop design v5 §4.3, "The open token": "Both are threaded into the scan (the Drive
// bumps the `Progress` per `exec` …)". Per spec; do not change without a spec citation
// proving otherwise.
#[test]
fn open_scan_with_threads_the_open_token_into_the_scan() {
    for (name, wiring) in [
        (
            "fn open_scan_spec(",
            "DiscSession::open_with(target, spec, halt)",
        ),
        ("fn open_scan_spec(", "session.attach_progress(progress);"),
        (
            "fn open_scan_spec(",
            "let opts = scan_options(raw_copy, halt);",
        ),
        ("fn open_scan_spec(", "session.scan_with(opts)"),
        (
            "fn open_scan_with(",
            "open_scan_spec(target, build_keyspec(credentials), raw_copy, halt, progress)",
        ),
        ("pub fn open_scan_from(", "key_sources: sources,"),
        (
            "pub fn open_scan_from(",
            "open_scan_spec(target, spec, raw_copy, halt, progress)",
        ),
        ("pub fn open_scan(", "open_scan_with("),
    ] {
        let source = source_of(name);
        assert!(source.contains(wiring), "{name} lacks {wiring}: {source}");
    }
}

// ── The watcher between the muxer and the front end ──

const DEST: &str = "mkv:///o.mkv";

fn written(ctx: &libfreemkv::Ctx, bytes: u64, total: u64) {
    let event = libfreemkv::Event::BytesWritten { bytes, total };
    ctx.events.event(&event);
}

fn durable(ctx: &libfreemkv::Ctx, bytes: u64, total: u64) {
    let event = libfreemkv::Event::BytesDurable { bytes, total };
    ctx.events.event(&event);
}

/// Whether `cond` holds within 5 s: a bridge that never fires fails the test, not hangs it.
fn soon(cond: impl Fn() -> bool) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    cond()
}

/// A front end that keeps every progress tick and never stops.
#[derive(Default)]
struct Ticks(Mutex<Vec<Progress>>);
impl Sink for Ticks {
    fn progress(&self, p: &Progress) {
        self.0.lock().unwrap().push(p.clone());
    }
}
impl Ticks {
    fn all(&self) -> Vec<Progress> {
        self.0.lock().unwrap().clone()
    }
    #[track_caller]
    fn await_count(&self, n: usize) {
        assert!(soon(|| self.all().len() == n), "{n}: {:?}", self.all());
    }
}

/// A point the watcher reaches once, where it waits for what the mux sends meanwhile.
struct Meeting {
    reached: Mutex<Option<Sender<()>>>,
    sent: Mutex<Option<Receiver<()>>>,
}

/// The watcher's side; and the mux's: `.0` tells it the point is reached, `.1` ends the wait.
fn meeting() -> (Meeting, (Receiver<()>, Sender<()>)) {
    let (reached, at_point) = channel();
    let (done, sent) = channel();
    let meeting = Meeting {
        reached: Mutex::new(Some(reached)),
        sent: Mutex::new(Some(sent)),
    };
    (meeting, (at_point, done))
}

impl Meeting {
    fn hold(&self) {
        let _ = self.reached.lock().unwrap().take().map(|t| t.send(()));
        if let Some(sent) = self.sent.lock().unwrap().take() {
            let _ = sent.recv_timeout(Duration::from_secs(5));
        }
    }
}

/// The mux's side of a [`Meeting`]: `send` while the watcher waits.
fn while_held((at_point, done): &(Receiver<()>, Sender<()>), send: impl FnOnce()) {
    let _ = at_point.recv_timeout(Duration::from_secs(5));
    send();
    let _ = done.send(());
}

// The Sink stops only the first time it is asked: only the check before the mux can see it.
#[test]
fn an_already_cancelled_sink_halts_the_mux_before_it_starts() {
    let asked = AtomicUsize::new(0);
    let sink = StopWhen(|| asked.fetch_add(1, Ordering::SeqCst) == 0);
    assert!(with_mux_watcher(&sink, DEST, |ctx| ctx.halt.is_cancelled()));
}

// The Sink stops only once the mux runs: only the watcher's poll can see it.
#[test]
fn a_cancel_during_the_mux_reaches_the_halt_token() {
    let started = AtomicBool::new(false);
    let sink = StopWhen(|| started.load(Ordering::SeqCst));
    let halted = with_mux_watcher(&sink, DEST, |ctx| {
        started.store(true, Ordering::SeqCst);
        soon(|| ctx.halt.is_cancelled())
    });
    assert!(halted);
}

#[test]
fn write_progress_reaches_the_sink_as_a_mux_progress_tick() {
    let sink = Ticks::default();
    with_mux_watcher(&sink, DEST, |ctx| {
        written(ctx, 4096, 8192);
        sink.await_count(1);
    });
    let p = &sink.all()[0];
    assert_eq!((&*p.pass, p.bytes_done, p.bytes_total), ("mux", 4096, 8192));
}

// The output opening reaches the sink with its dest, title and file identity (the front ends
// print the pre-mux note there), even when the mux returns before the watcher's next poll.
#[test]
fn output_opened_reaches_the_sink_even_from_a_mux_that_returns_at_once() {
    type Seen = (String, usize, Option<(u64, u64)>);
    #[derive(Default)]
    struct Opened(Mutex<Vec<Seen>>);
    impl Sink for Opened {
        fn event(&self, e: &Event<'_>) {
            if let Event::OutputOpened { dest, title, file } = e {
                let seen = (dest.to_string(), title.streams.len(), *file);
                self.0.lock().unwrap().push(seen);
            }
        }
    }
    let sink = Opened::default();
    with_mux_watcher(&sink, "mpg:///o.mpg", |ctx| {
        ctx.events.event(&libfreemkv::Event::OutputOpened {
            title: &DiscTitle::empty(),
            file: Some((7, 42)),
        });
    });
    let want = ("mpg:///o.mpg".to_string(), 0, Some((7, 42)));
    assert_eq!(*sink.0.lock().unwrap(), [want]);
}

// ET23 `mux_close_flush_progress_reaches_sink` — stop design v5 §4.5: each `BytesDurable`
// event becomes `Sink::progress(pass: "sync")`; no call when nothing moves.
#[test]
fn mux_close_flush_progress_reaches_sink() {
    let sink = Ticks::default();
    with_mux_watcher(&sink, DEST, |ctx| {
        std::thread::sleep(Duration::from_millis(250));
        sink.await_count(0);
        durable(ctx, 1 << 20, 4 << 20);
        durable(ctx, 2 << 20, 4 << 20);
        sink.await_count(2);
    });
    for (p, done) in sink.all().iter().zip([1 << 20, 2 << 20]) {
        assert_eq!(
            (&*p.pass, p.bytes_done, p.bytes_total),
            ("sync", done, 4 << 20)
        );
    }
}

// A tick sent while the watcher sits between its drain and its `done` check still
// arrives: its cancel poll (in that window) lets the mux send its last tick and return.
#[test]
fn a_last_tick_sent_as_the_mux_returns_reaches_the_sink() {
    struct Gate(Ticks, AtomicUsize, Meeting);
    impl Sink for Gate {
        fn progress(&self, p: &Progress) {
            self.0.progress(p);
        }
        // Poll 0 is the caller's pre-check; poll 1 is the watcher's first.
        fn should_cancel(&self) -> bool {
            if self.1.fetch_add(1, Ordering::SeqCst) == 1 {
                self.2.hold();
                std::thread::sleep(Duration::from_millis(50));
            }
            false
        }
    }
    let (meeting, mux) = meeting();
    let sink = Gate(Ticks::default(), AtomicUsize::new(0), meeting);
    with_mux_watcher(&sink, DEST, |ctx| {
        while_held(&mux, || {
            written(ctx, 4 << 20, 4 << 20);
            durable(ctx, 4 << 20, 4 << 20);
        });
    });
    let ticks = sink.0.all();
    let passes: Vec<&str> = ticks.iter().map(|p| p.pass.as_ref()).collect();
    assert_eq!(passes, ["mux", "sync"]);
}

// The watcher reads the ticks before the openings, so a tick it reports never overtakes an
// opening sent before it: what arrives while an opening is reported waits for the next drain.
#[test]
fn ticks_are_read_before_the_openings_they_follow() {
    struct Gate(Mutex<Vec<String>>, Meeting);
    impl Gate {
        fn say(&self, what: &str) {
            self.0.lock().unwrap().push(what.to_string());
        }
    }
    impl Sink for Gate {
        fn should_cancel(&self) -> bool {
            self.say("poll");
            false
        }
        fn progress(&self, p: &Progress) {
            self.say(&p.pass);
        }
        fn event(&self, e: &Event<'_>) {
            if let Event::OutputOpened { .. } = e {
                self.say("opened");
                self.1.hold();
            }
        }
    }
    let (meeting, mux) = meeting();
    let sink = Gate(Mutex::default(), meeting);
    with_mux_watcher(&sink, DEST, |ctx| {
        ctx.events.event(&libfreemkv::Event::OutputOpened {
            title: &DiscTitle::empty(),
            file: None,
        });
        while_held(&mux, || {
            written(ctx, 1, 2);
            durable(ctx, 1, 2);
        });
    });
    let said = sink.0.lock().unwrap();
    let at = said.iter().position(|s| s == "opened").unwrap();
    assert_eq!(said[at..at + 4], ["opened", "poll", "mux", "sync"]);
}

// A panic inside the mux must still release the watcher, or an unwind skips storing `done`
// and the watcher loops forever — a hang, not a failure. Bounded here for that reason.
#[test]
fn a_panicking_mux_still_releases_the_watcher() {
    let (tx, rx) = channel::<()>();
    std::thread::spawn(move || {
        let r = std::panic::catch_unwind(|| {
            with_mux_watcher(&NoopSink, DEST, |_ctx| panic!("mux blew up"))
        });
        assert!(r.is_err(), "the panic must still propagate to the caller");
        let _ = tx.send(());
    });
    let released = rx.recv_timeout(Duration::from_secs(10));
    assert!(released.is_ok(), "the watcher still loops");
}

// Under a run whose watcher already polls the sink, the mux watcher asks it only once, before
// the mux starts; it still drains progress.
#[test]
fn a_run_polled_sink_is_asked_once_by_the_mux_watcher() {
    #[derive(Default)]
    struct Asks(AtomicUsize, Ticks);
    impl Sink for Asks {
        fn should_cancel(&self) -> bool {
            self.0.fetch_add(1, Ordering::SeqCst);
            false
        }
        fn progress(&self, p: &Progress) {
            self.1.progress(p);
        }
    }
    let sink = Asks::default();
    let halt = libfreemkv::Halt::new();
    with_mux_watcher_for(&sink, DEST, Some(halt), true, None, |ctx| {
        written(ctx, 1, 2);
        std::thread::sleep(Duration::from_millis(350));
    });
    assert_eq!(sink.0.load(Ordering::SeqCst), 1, "only the pre-check");
    assert_eq!(sink.1.all().len(), 1);
}

// Per-frame ticks overwrite one slot: a take sees only the newest, and nothing until the next.
#[test]
fn the_latest_write_tick_is_taken_once() {
    let w = LatestWritten::default();
    assert_eq!(w.take(), None, "no tick yet");
    w.store(1, 10);
    w.store(2, 10);
    w.store(3, 12);
    assert_eq!(w.take(), Some((3, 12)));
    assert_eq!(w.take(), None, "taken already");
    w.store(4, 12);
    assert_eq!(w.take(), Some((4, 12)));
}

// A burst of ticks between two watcher drains reaches the sink as its newest value.
#[test]
fn a_burst_of_write_ticks_reaches_the_sink_as_the_newest() {
    let sink = Ticks::default();
    with_mux_watcher(&sink, DEST, |ctx| {
        for bytes in 1..=1000 {
            written(ctx, bytes, 1000);
        }
    });
    let ticks = sink.all();
    let last = ticks.last().expect("a tick was recorded");
    assert_eq!((last.bytes_done, last.bytes_total), (1000, 1000));
    assert!(ticks.windows(2).all(|w| w[0].bytes_done < w[1].bytes_done));
}

// A close flush carries a speed and time left once two of its events are apart.
#[test]
fn a_close_flush_reports_its_speed() {
    let sink = Ticks::default();
    with_mux_watcher(&sink, DEST, |ctx| {
        durable(ctx, 1 << 20, 4 << 20);
        sink.await_count(1);
        std::thread::sleep(Duration::from_millis(50));
        durable(ctx, 2 << 20, 4 << 20);
        sink.await_count(2);
    });
    let second = &sink.all()[1];
    assert!(
        second.speed_bps > 0 && second.eta_secs.is_some(),
        "{second:?}"
    );
}

// The mux and its close flush move bytes between files: no optical drive's speed cap.
#[test]
fn a_mux_and_its_flush_are_not_capped_at_a_drives_speed() {
    type Tell = fn(&libfreemkv::Ctx, u64, u64);
    for (pass, send) in [("mux", written as Tell), ("sync", durable)] {
        let sink = Ticks::default();
        with_mux_watcher(&sink, DEST, |ctx| {
            send(ctx, 1, 1 << 41);
            sink.await_count(1);
            send(ctx, 1 << 40, 1 << 41);
            sink.await_count(2);
        });
        let second = &sink.all()[1];
        assert_eq!(second.pass, pass);
        assert!(second.speed_bps > 1024 << 20, "{second:?}");
    }
}

// Bench (run with `--release -- --ignored bench_`): the cost of one per-frame write-progress
// event through the watcher bridge; a 2 h UHD title emits about 10M of them.
#[test]
#[ignore = "bench"]
fn bench_mux_progress_events() {
    const N: u64 = 10_000_000;
    let ns = with_mux_watcher(&NoopSink, DEST, |ctx| {
        let t0 = std::time::Instant::now();
        for bytes in 0..N {
            written(ctx, bytes, N);
        }
        t0.elapsed().as_nanos() as f64 / N as f64
    });
    eprintln!("bench_mux_progress_events: {N} events, {ns:.1} ns/event");
}
