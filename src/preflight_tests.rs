use super::*;
use crate::StreamFilter;
use crate::job::RipMode;

#[test]
fn unknown_episode_roster_blocks_every_automatic_route_but_not_explicit_choices() {
    let mut disc = disc_with(2, false, false);
    for title in &mut disc.titles {
        title.duration_secs = 2400.0;
    }
    let mut job = Job::new("iso://fixture", "mkv://fixture");
    job.selection = Selection::Episodes;
    let review = crate::SelectionReview {
        reason: crate::SelectionReviewReason::MissingEpisodeRoster,
        candidates: vec![0, 1],
    };
    assert_eq!(
        crate::resolve_selection(&disc, &job.selection, &StreamFilter::All, None),
        Err(review.clone())
    );
    assert_eq!(
        crate::resolve_selection(&disc, &job.selection, &job.streams.audio, None),
        Err(review)
    );
    assert_eq!(
        preflight(&disc, &job).reasons(),
        &[Reason::with_detail(
            "selection-review-required",
            "missing-episode-roster"
        )]
    );
    job.selection = Selection::Titles(vec![1, 0]);
    assert_eq!(
        crate::resolve_selection(&disc, &job.selection, &job.streams.audio, None).unwrap(),
        vec![1, 0]
    );
    assert_eq!(preflight(&disc, &job), Preflight::Ready);
}

// Multipass implies raw, and the engine must be the place that knows it.
// Decryption is orthogonal to the read policy (EO6): a decrypting multipass job is not
// blocked for being multipass.
#[test]
fn a_decrypting_multipass_job_is_not_blocked_for_being_multipass() {
    let disc = disc_with(2, false, false);
    let mut job = Job::new("disc:///dev/sg0", "iso:///tmp/out.iso");
    job.mode = RipMode::Multi;
    job.raw = false;
    let pf = preflight(&disc, &job);
    assert!(pf.reasons().is_empty(), "{pf:?}");
}

// Every reason key this module can emit must be documented where a front-end will look for
// it.
#[test]
fn every_emitted_reason_key_is_documented() {
    let src = include_str!("preflight.rs");
    let guide = include_str!("../USING_THE_ENGINE.md");
    // The `Reason.key` rustdoc: inside the struct, i.e. between its
    // declaration and the `impl` that follows.
    let doc_block = src
        .split_once("pub struct Reason")
        .expect("the file has a Reason struct")
        .1
        .split_once("impl Reason")
        .expect("the struct is followed by its impl")
        .0;

    let mut keys: Vec<&str> = Vec::new();
    for marker in ["Reason::new(", "Reason::with_detail("] {
        // A call may wrap, so the key is whatever literal opens its arguments.
        for part in src.split(marker).skip(1) {
            if let Some(rest) = part.trim_start().strip_prefix('"') {
                keys.push(rest.split('"').next().expect("a closed string literal"));
            }
        }
    }
    keys.sort_unstable();
    keys.dedup();
    assert!(
        keys.len() >= 8,
        "fixture check: expected at least the eight known keys, found {keys:?}"
    );

    for key in keys {
        assert!(
            doc_block.contains(key),
            "reason key {key:?} is emitted but not listed on `Reason.key`"
        );
        assert!(
            guide.contains(key),
            "reason key {key:?} is emitted but not listed in USING_THE_ENGINE.md"
        );
    }
}

// An AacsState as a scan leaves it: it carries no key (KU-X2), so no preflight gate
// accepts it without the rip's key set (KU-X1).
fn resolved_aacs() -> libfreemkv::AacsState {
    libfreemkv::test_util::aacs_state().build()
}

// A minimal scanned Disc with `n` titles, encrypted flag, and key presence.
// Disc has all-pub fields, so an external crate can build a test fixture.
fn disc_with(n: usize, encrypted: bool, has_aacs_key: bool) -> libfreemkv::Disc {
    let titles = (0..n).map(|_| libfreemkv::DiscTitle::empty()).collect();
    libfreemkv::Disc {
        volume_id: "TEST".into(),
        meta_title: None,
        format: libfreemkv::DiscFormat::BluRay,
        capacity_sectors: 1000,
        capacity_bytes: 1000 * 2048,
        layers: 1,
        titles,
        region: libfreemkv::disc::DiscRegion::Free,
        aacs: if has_aacs_key {
            Some(resolved_aacs())
        } else {
            None
        },
        css: None,
        encrypted,
        aacs_error: None,
        css_error: None,
        layer_map: None,
        content_format: libfreemkv::ContentFormat::BdTs,
    }
}

#[test]
fn ready_on_clean_unencrypted_disc() {
    let d = disc_with(3, false, false);
    let j = Job::new("iso://x.iso", "/out");
    assert_eq!(preflight(&d, &j), Preflight::Ready);
}

#[test]
fn blocks_when_no_titles() {
    let d = disc_with(0, false, false);
    let j = Job::new("iso://x.iso", "/out");
    let pf = preflight(&d, &j);
    assert!(!pf.is_ready());
    assert_eq!(pf.reasons()[0].key, "no-titles");
}

#[test]
fn blocks_encrypted_without_key_unless_raw() {
    let d = disc_with(2, true, false);
    let j = Job::new("iso://x.iso", "/out");
    let pf = preflight(&d, &j);
    assert!(pf.reasons().iter().any(|r| r.key == "encrypted-no-key"));

    // Raw passes the decrypt gate (user wants ciphertext).
    let raw_job = Job {
        raw: true,
        ..Job::new("iso://x.iso", "/out")
    };
    assert_eq!(preflight(&d, &raw_job), Preflight::Ready);
}

// KU §3.5: the rip's key set keys the disc. KU §8.2 KU-X1: "Remove the legacy gate
// fallback", so keys banked on the disc alone do not.
#[test]
fn encrypted_is_ready_with_a_set_not_with_banked_keys() {
    use crate::test_fixtures::{Answer, Calls, K1, bd_image, resolve};
    let fx = bd_image(&[Some(K1)], 1);
    let scope = libfreemkv::keys::KeyScope::Titles(vec![0]);
    let set = resolve(&fx, scope, &[(Answer::Keydb, &[K1])], &Calls::default()).unwrap();
    let j = Job::new("iso://x.iso", "/out");
    assert_eq!(
        preflight(&fx.disc, &j.clone().with_keys(set)),
        Preflight::Ready
    );
    let banked = preflight(&disc_with(2, true, true), &j);
    assert!(banked.reasons().iter().any(|r| r.key == "encrypted-no-key"));
}

// A set resolved for title 0 does not key title 1: the executors refuse a title outside
// the set's scope, so preflight must not report Ready for it.
#[test]
fn a_set_that_does_not_cover_the_selection_is_not_keyed() {
    use crate::test_fixtures::{Answer, Calls, K1, K2, bd_image, resolve};
    let fx = bd_image(&[Some(K1), Some(K2)], 2);
    let scope = libfreemkv::keys::KeyScope::Titles(vec![0]);
    let set = resolve(&fx, scope, &[(Answer::Keydb, &[K1])], &Calls::default()).unwrap();
    let job = |sel| Job {
        selection: sel,
        ..Job::new("iso://x.iso", "/out").with_keys(set.clone())
    };
    assert_eq!(
        preflight(&fx.disc, &job(Selection::Titles(vec![0]))),
        Preflight::Ready
    );
    for sel in [Selection::Titles(vec![1]), Selection::All] {
        let pf = preflight(&fx.disc, &job(sel.clone()));
        assert!(
            pf.reasons().iter().any(|r| r.key == "encrypted-no-key"),
            "{sel:?} reaches a title the set does not key: {pf:?}"
        );
    }
    // A multipass image is the whole disc, whatever titles are selected.
    let mut multi = job(Selection::Titles(vec![0]));
    multi.mode = RipMode::Multi;
    let pf = preflight(&fx.disc, &multi);
    assert!(
        pf.reasons().iter().any(|r| r.key == "encrypted-no-key"),
        "{pf:?}"
    );
}

// `is_ready` is the accessor a front-end greys out Start on; assert both directions against
// it, and against `reasons()`.
#[test]
fn is_ready_agrees_with_the_variant_in_both_directions() {
    let ready = preflight(
        &disc_with(2, false, false),
        &Job::new("iso://x.iso", "/out"),
    );
    assert!(ready.is_ready(), "a runnable job must report ready");
    assert!(ready.reasons().is_empty(), "ready carries no reasons");

    let blocked = preflight(
        &disc_with(0, false, false),
        &Job::new("iso://x.iso", "/out"),
    );
    assert!(!blocked.is_ready());
    assert!(!blocked.reasons().is_empty());
}

#[test]
fn blocks_encrypted_placeholder_aacs_without_key_material() {
    // A scan leaves `aacs = Some(..)` with no key material. preflight must NOT treat
    // that as keyed (gating on `aacs.is_some()` did); with no key set nothing is keyed.
    let d = disc_with(2, true, true);
    let pf = preflight(&d, &Job::new("iso://x.iso", "/out"));
    assert!(pf.reasons().iter().any(|r| r.key == "encrypted-no-key"));
}

#[test]
fn blocks_out_of_range_explicit_title() {
    let d = disc_with(2, false, false);
    let j = Job {
        selection: Selection::Titles(vec![0, 5]),
        ..Job::new("iso://x.iso", "/out")
    };
    let pf = preflight(&d, &j);
    let r = pf
        .reasons()
        .iter()
        .find(|r| r.key == "title-out-of-range")
        .expect("expected out-of-range reason");
    assert_eq!(r.detail.as_deref(), Some("5"));
}

// `Ready` has to mean the rip will actually rip something.
#[test]
fn ready_implies_the_selection_resolves_to_at_least_one_title() {
    let mut d = disc_with(3, false, false);
    for t in d.titles.iter_mut() {
        t.duration_secs = f64::NAN;
    }
    let j = Job {
        selection: Selection::Longest,
        ..Job::new("iso://x.iso", "/out")
    };

    // The property, stated against the owner of the policy: preflight may
    // not report Ready for a selection that resolves to nothing.
    let pf = preflight(&d, &j);
    let resolved =
        crate::mux::resolve_selection(&d, &j.selection, &StreamFilter::All, None).unwrap();
    assert!(
        resolved.is_empty(),
        "fixture invalid: Longest must resolve to nothing when no duration \
             is measurable, got {resolved:?}"
    );
    assert!(
        !pf.is_ready(),
        "preflight reported Ready for a selection that resolves to no \
             title — the rip would write nothing and exit 0"
    );
    assert!(
        pf.reasons().iter().any(|r| r.key == "empty-selection"),
        "expected empty-selection, got {:?}",
        pf.reasons()
    );

    // And a measurable disc is untouched: one title resolves, Ready holds.
    d.titles[1].duration_secs = 120.0;
    let pf = preflight(&d, &j);
    assert!(
        pf.is_ready(),
        "a disc with one measurable runtime must still be rippable: {pf:?}"
    );
}

/// An explicit selection that is entirely out of range must keep reporting
/// the reason that names the offending index — the new resolves-to-nothing
/// gate must not displace or duplicate it.
#[test]
fn an_all_out_of_range_explicit_selection_still_names_the_index() {
    let d = disc_with(2, false, false);
    let j = Job {
        selection: Selection::Titles(vec![7]),
        ..Job::new("iso://x.iso", "/out")
    };
    let pf = preflight(&d, &j);
    assert!(!pf.is_ready());
    let keys: Vec<&str> = pf.reasons().iter().map(|r| r.key.as_str()).collect();
    assert_eq!(
        keys,
        vec!["title-out-of-range"],
        "the specific reason must survive, unduplicated"
    );
}

// A title carrying exactly the audio languages named and no subtitles.
fn title_with_audio(langs: &[&str]) -> libfreemkv::DiscTitle {
    let mut t = libfreemkv::DiscTitle::empty();
    t.duration_secs = 3600.0;
    for (i, l) in langs.iter().enumerate() {
        t.streams
            .push(libfreemkv::Stream::Audio(libfreemkv::AudioStream {
                pid: 0x1100 + i as u16,
                codec: libfreemkv::Codec::TrueHd,
                channels: libfreemkv::AudioChannels::Stereo,
                language: (*l).into(),
                sample_rate: libfreemkv::SampleRate::S48,
                secondary: false,
                purpose: libfreemkv::LabelPurpose::Normal,
                label: Default::default(),
            }));
    }
    t
}

fn disc_with_titles(titles: Vec<libfreemkv::DiscTitle>) -> libfreemkv::Disc {
    let mut d = disc_with(0, false, false);
    d.titles = titles;
    d
}

fn audio_job(langs: &[&str]) -> Job {
    Job::new("iso://x.iso", "/out").with_audio(crate::job::StreamFilter::Langs(
        langs.iter().map(|s| s.to_string()).collect(),
    ))
}

// `-a jpn` on a disc with no Japanese audio must be REFUSED, not run.
#[test]
fn a_language_no_selected_title_carries_is_refused() {
    let d = disc_with_titles(vec![title_with_audio(&["eng", "deu"])]);
    let pf = preflight(&d, &audio_job(&["jpn"]));
    assert!(
        !pf.is_ready(),
        "a rip that cannot honour its own audio request must not report \
             Ready: {pf:?}"
    );
    let r = pf
        .reasons()
        .iter()
        .find(|r| r.key == "language-unmatched")
        .unwrap_or_else(|| panic!("expected language-unmatched, got {:?}", pf.reasons()));
    assert_eq!(
        r.detail.as_deref(),
        Some("audio"),
        "the reason must name the class the front-end has to explain"
    );

    // A language the disc DOES carry is untouched — including via its
    // bibliographic code, which is how discs label tracks.
    for ok in [vec!["eng"], vec!["ger"], vec!["jpn", "eng"]] {
        let pf = preflight(&d, &audio_job(&ok));
        assert!(
            pf.is_ready(),
            "{ok:?} is satisfiable on this disc and must not block: {pf:?}"
        );
    }
}

/// The gate is about the RIP, not about one title: a batch where some
/// selected title carries the language still runs. Only a request no
/// selected title can satisfy is refused.
#[test]
fn a_language_present_on_one_selected_title_does_not_block_the_batch() {
    let d = disc_with_titles(vec![
        title_with_audio(&["eng"]),
        title_with_audio(&["jpn", "eng"]),
    ]);
    let j = Job {
        selection: Selection::All,
        ..audio_job(&["jpn"])
    };
    assert!(
        preflight(&d, &j).is_ready(),
        "one title carries the language; the rip can honour the request"
    );

    // Selecting only the title that lacks it is refused, though.
    let j = Job {
        selection: Selection::Titles(vec![0]),
        ..audio_job(&["jpn"])
    };
    assert!(
        preflight(&d, &j)
            .reasons()
            .iter()
            .any(|r| r.key == "language-unmatched"),
        "the only selected title has no Japanese audio"
    );
}

/// A title with NO audio at all is not a language miss: there was never a
/// track to keep, and blocking would refuse every silent-title rip.
#[test]
fn a_class_the_disc_lacks_entirely_is_not_a_language_miss() {
    let d = disc_with_titles(vec![title_with_audio(&[])]);
    assert!(
        preflight(&d, &audio_job(&["jpn"])).is_ready(),
        "a title with no audio streams cannot 'miss' an audio language"
    );
}

// English audio plus one full and one forced subtitle in `sub` and `forced`.
fn title_with_subs(sub: &str, forced: &str) -> libfreemkv::DiscTitle {
    let mut t = title_with_audio(&["eng"]);
    for (i, (lang, forced)) in [(sub, false), (forced, true)].into_iter().enumerate() {
        t.streams
            .push(libfreemkv::Stream::Subtitle(libfreemkv::SubtitleStream {
                pid: 0x1200 + i as u16,
                codec: libfreemkv::Codec::Pgs,
                language: lang.into(),
                forced,
                qualifier: libfreemkv::LabelQualifier::None,
                codec_data: None,
            }));
    }
    t
}

fn unmatched(pf: &Preflight) -> Vec<&str> {
    pf.reasons()
        .iter()
        .filter(|r| r.key == "language-unmatched")
        .filter_map(|r| r.detail.as_deref())
        .collect()
}

// Both subtitle sides are judged on their own, across the whole selection.
#[test]
fn a_subtitle_language_no_selected_title_carries_is_refused() {
    let d = disc_with_titles(vec![
        title_with_subs("eng", "eng"),
        title_with_subs("fra", "fra"),
    ]);
    let job = |sel: Selection, sub: &str, forced: &str| {
        Job::new("iso://x.iso", "/out")
            .with_selection(sel)
            .with_subtitles(crate::job::StreamFilter::Langs(vec![sub.into()]))
            .with_forced_subtitles(crate::job::StreamFilter::Langs(vec![forced.into()]))
    };
    assert!(preflight(&d, &job(Selection::All, "fra", "eng")).is_ready());
    let only_first = Selection::Titles(vec![0]);
    assert_eq!(
        unmatched(&preflight(&d, &job(only_first.clone(), "fra", "eng"))),
        ["subtitle"]
    );
    assert_eq!(
        unmatched(&preflight(&d, &job(Selection::All, "eng", "deu"))),
        ["subtitle_forced"]
    );
    let every = Job {
        selection: only_first,
        ..job(Selection::All, "fra", "deu")
            .with_audio(crate::job::StreamFilter::Langs(vec!["jpn".into()]))
    };
    assert_eq!(
        unmatched(&preflight(&d, &every)),
        ["audio", "subtitle", "subtitle_forced"]
    );
}

// A tag that names no language is refused as such, before any stream is judged: the
// rip would otherwise fail on it after opening the image.
#[test]
fn an_unknown_language_tag_is_refused_by_name() {
    let d = disc_with_titles(vec![title_with_audio(&["eng"])]);
    for tags in [vec!["eng", "Klingonish"], vec!["Klingonish"]] {
        let pf = preflight(&d, &audio_job(&tags));
        let keys: Vec<_> = pf
            .reasons()
            .iter()
            .map(|r| (r.key.as_str(), r.detail.as_deref()))
            .collect();
        assert_eq!(keys, [("unknown-language", Some("Klingonish"))], "{tags:?}");
    }
}

#[test]
fn blocks_empty_explicit_selection() {
    let d = disc_with(2, false, false);
    let j = Job {
        selection: Selection::Titles(vec![]),
        ..Job::new("iso://x.iso", "/out")
    };
    let pf = preflight(&d, &j);
    assert!(pf.reasons().iter().any(|r| r.key == "empty-selection"));
}

#[test]
fn numeric_batch_refuses_a_later_title_with_fewer_tracks() {
    let disc = disc_with_titles(vec![
        title_with_audio(&["eng", "fra"]),
        title_with_audio(&["eng"]),
    ]);
    let mut job = Job::new("iso://x.iso", "/out").with_audio(StreamFilter::Indices(vec![1, 2]));
    job.selection = Selection::All;
    assert_eq!(
        preflight(&disc, &job).reasons(),
        &[Reason::with_detail(
            "stream-index-out-of-range",
            "2:audio:2:1"
        )]
    );
    job.selection = Selection::Titles(vec![0]);
    assert!(preflight(&disc, &job).is_ready());
}

// An image or folder output is decrypted whole, so a set keying only titles does not key it.
#[test]
fn a_titles_only_set_does_not_key_an_image() {
    use crate::test_fixtures::{Answer, Calls, K1, bd_image, resolve};
    let fx = bd_image(&[Some(K1)], 1);
    let set = |scope| resolve(&fx, scope, &[(Answer::Keydb, &[K1])], &Calls::default()).unwrap();
    let titles = set(libfreemkv::keys::KeyScope::Titles(vec![0]));
    let whole = set(libfreemkv::keys::KeyScope::WholeDisc);
    for dest in ["iso://o.iso", "dir:///o"] {
        let job = Job::new("iso://x.iso", dest);
        let pf = preflight(&fx.disc, &job.clone().with_keys(titles.clone()));
        assert!(
            pf.reasons().iter().any(|r| r.key == "encrypted-no-key"),
            "{dest}: {pf:?}"
        );
        let pf = preflight(&fx.disc, &job.with_keys(whole.clone()));
        assert_eq!(pf, Preflight::Ready, "{dest}");
    }
}

// `null://` from a drive reads the whole disc, so its keys must cover the whole disc; from
// an image it is a title mux to the bit bucket.
#[test]
fn a_drive_read_test_needs_the_whole_disc_keyed() {
    use crate::test_fixtures::{Answer, Calls, K1, bd_image, resolve};
    let fx = bd_image(&[Some(K1)], 1);
    let set = |scope| resolve(&fx, scope, &[(Answer::Keydb, &[K1])], &Calls::default()).unwrap();
    let titles = set(libfreemkv::keys::KeyScope::Titles(vec![0]));
    let whole = set(libfreemkv::keys::KeyScope::WholeDisc);
    let drive = Job::new("disc:///dev/sg0", "null://");
    let pf = preflight(&fx.disc, &drive.clone().with_keys(titles.clone()));
    assert!(
        pf.reasons().iter().any(|r| r.key == "encrypted-no-key"),
        "{pf:?}"
    );
    assert_eq!(
        preflight(&fx.disc, &drive.with_keys(whole)),
        Preflight::Ready
    );
    let image = Job::new("iso://x.iso", "null://").with_keys(titles);
    assert_eq!(preflight(&fx.disc, &image), Preflight::Ready);
}

// An image or folder run copies every title and stream: no stream or episode choice blocks
// it, while a title rip with the same choice is blocked.
#[test]
fn an_image_or_folder_job_ignores_the_title_choices() {
    let disc = disc_with_titles(vec![title_with_audio(&["eng"]), title_with_audio(&["eng"])]);
    let jobs = |dest: &str| {
        let job = Job::new("iso://x.iso", dest);
        let audio = |f| job.clone().with_audio(f);
        let mut episodes = job.clone();
        episodes.selection = Selection::Episodes;
        [
            audio(StreamFilter::Langs(vec!["jpn".into()])),
            audio(StreamFilter::Langs(vec!["Klingonish".into()])),
            audio(StreamFilter::Indices(vec![9])),
            episodes,
        ]
    };
    for dest in ["iso:///o.iso", "dir:///o"] {
        for job in jobs(dest) {
            assert_eq!(preflight(&disc, &job), Preflight::Ready, "{job:?}");
        }
    }
    for job in jobs("mkv:///o.mkv") {
        assert!(!preflight(&disc, &job).is_ready(), "{job:?}");
    }
}

// Forensic keys still Pending block only a title that reads the forensic clip.
#[test]
fn a_pending_forensic_clip_blocks_only_the_titles_that_read_it() {
    use crate::test_fixtures::{
        Answer, Calls, Damage, Drive, F1, F2, K1, K2, fmts_factory, fmts_image,
    };
    use libfreemkv::keys::{KeyRing, KeyScope};
    let fx = fmts_image();
    let (clip, _) = fx.img.files[1];
    let drive = Drive::new(&fx.img.image);
    drive.set(Damage::Range(clip, clip + 16 * 3));
    let f = fmts_factory(&[(Answer::Keydb, &[K1, K2])], &[F1, F2], &Calls::default());
    let pending = KeyRing::acquire_for_disc(
        &fx.disc,
        &mut drive.clone(),
        KeyScope::Titles(vec![0, 1]),
        &f,
        Default::default(),
        &libfreemkv::Ctx::default(),
    )
    .unwrap()
    .keys;
    assert!(pending.forensic_pending());
    let job = |title| {
        let mut job = Job::new("iso://x.iso", "mkv:///o.mkv").with_keys(pending.clone());
        job.selection = Selection::Titles(vec![title]);
        job
    };
    assert_eq!(preflight(&fx.disc, &job(0)), Preflight::Ready);
    let pf = preflight(&fx.disc, &job(1));
    assert!(
        pf.reasons().iter().any(|r| r.key == "encrypted-no-key"),
        "{pf:?}"
    );
}

// An image copies every title: an empty title list stops only a title rip.
#[test]
fn an_empty_title_list_does_not_block_an_image() {
    let d = disc_with(2, false, false);
    let job = |dest: &str| Job {
        selection: Selection::Titles(vec![]),
        ..Job::new("disc:///dev/sg0", dest)
    };
    assert_eq!(preflight(&d, &job("iso:///tmp/o.iso")), Preflight::Ready);
    assert!(!preflight(&d, &job("mkv:///tmp/o.mkv")).is_ready());
}
