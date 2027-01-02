//! Every type a consumer can OBTAIN must also be NAMEABLE.
//!
//! A `pub` type inside a private module that is not re-exported can be bound by
//! inference but can never be written in a signature, a struct field, or a
//! turbofish. `RipMode` was the sharp case: `RipMode::Multi` was unreachable
//! through the public API before its re-export.
//!
//! These are compile-time assertions — if an export is dropped this file stops
//! compiling, which a doc test or a runtime check could not catch.

/// The multipass mode selector, and the builder that takes it.
#[test]
fn rip_mode_is_nameable_and_settable() {
    let mode: freemkv_engine::RipMode = freemkv_engine::RipMode::Multi;
    let job = freemkv_engine::Job::new("iso://in.iso", "mkv://out.mkv").with_mode(mode);
    assert!(matches!(job.mode, freemkv_engine::RipMode::Multi));

    // The field is settable directly too — the other half of the API.
    let mut j2 = freemkv_engine::Job::new("iso://in.iso", "mkv://out.mkv");
    j2.mode = freemkv_engine::RipMode::Single;
    assert!(matches!(j2.mode, freemkv_engine::RipMode::Single));
}

/// Types returned by exported functions must be nameable, or a front-end
/// cannot store the value it was just handed.
#[test]
fn returned_types_are_nameable() {
    fn _holds_multipass_result(_: freemkv_engine::MultipassResult) {}
    fn _holds_pass_plan(_: freemkv_engine::PassPlan) {}
    fn _holds_rip_file(_: freemkv_engine::RipFile) {}
    fn _holds_unmatched(_: Vec<freemkv_engine::UnmatchedClass>) {}
    // `Preflight::Blocked` carries these; a UI must destructure it.
    fn _holds_reasons(_: &[freemkv_engine::Reason]) {}
    fn _holds_opened(_: freemkv_engine::OpenedImage) {}
    fn _holds_remux(_: freemkv_engine::RemuxReport) {}
    // A remux error's kept output: a front end shows `kept`.
    fn _holds_unpublished(e: &std::io::Error) -> Option<&std::path::Path> {
        freemkv_engine::RemuxUnpublished::of(e).map(|u| u.kept.as_path())
    }
    fn _holds_event(_: freemkv_engine::Event<'_>) {}
}

/// The library types in the engine's own API are the engine's too: a front end names them without
/// depending on libfreemkv.
#[test]
fn library_types_of_the_api_are_nameable_through_the_engine() {
    use freemkv_engine as e;
    fn _is<T>(_: &T) {}
    fn _held(held: e::Held<'_>) {
        match held {
            e::Held::Session(session) => _is::<e::DiscSession>(session),
            e::Held::Disc { disc, reader } => {
                _is::<e::Disc>(disc);
                let _: &mut dyn e::SectorSource = reader;
            }
            e::Held::Title { title, .. } => _is::<e::ScannedTitle>(&title),
            e::Held::Host { .. } => {}
        }
    }
    fn _with(with: e::RunWith<'_>) {
        _is::<Option<e::KeySourceFactory>>(&with.sources);
        _is::<Option<e::KeyRing>>(&with.keys);
        _is::<Option<std::sync::Arc<dyn e::Events>>>(&with.events);
    }
    fn _report(report: e::Report) {
        match report {
            e::Report::Image { names, .. } => _is::<Option<e::DecryptedNames>>(&names),
            e::Report::Tree { extract } => _is::<e::ExtractResult>(&extract),
            e::Report::Title { outcome } => _is::<e::MuxOutcome>(&outcome),
        }
    }
    fn _event(event: e::Event<'_>) {
        match event {
            e::Event::Keys { trace, .. } => _is::<e::ResolutionTrace>(trace),
            e::Event::Pass(pass) => _is::<e::PassProgress>(pass),
            _ => {}
        }
    }
    let _: fn(e::DeviceTarget, Option<e::DriveCredentials>, bool) -> e::Result<e::DiscSession> =
        e::open_scan;
    let _: fn(&e::KeyParamsData) -> Vec<Box<dyn e::KeySource>> = e::KeyParamsData::sources;
    let _: fn(&e::Disc, &[usize], e::keys::RipOutput) -> e::KeyScope = e::keys::rip_scope;
    let _: fn(&e::Disc, &e::KeyRing) -> e::DecryptStatus = e::keys::key_status;
    let _ = (e::Liveness::new, e::Error::code);
}

/// `resolve_stream_selection` is referenced by `StreamFilter`'s own doc as
/// `[crate::resolve_stream_selection]` and by the CHANGELOG, so the intra-doc
/// link was pointing at something no consumer could call.
#[test]
fn documented_free_functions_are_callable() {
    let _: fn(
        &libfreemkv::DiscTitle,
        &freemkv_engine::StreamFilter,
        &freemkv_engine::StreamFilter,
    ) -> Result<libfreemkv::StreamSelection, freemkv_engine::StreamSelError> =
        freemkv_engine::resolve_stream_selection;
}

/// A front end asks a mapfile whether its image is raw before it reuses or replaces the image.
#[test]
fn a_mapfile_tells_a_front_end_whether_its_image_is_raw() {
    let _: fn(&freemkv_engine::Mapfile) -> Option<bool> = freemkv_engine::Mapfile::is_raw;
}

// Forced subtitles are selectable independently of normal ones. `SubtitleFilter`
// lives in a private module, so without its re-export it would be bindable by
// inference but unwritable in a signature — the failure this file exists to catch.
#[test]
fn forced_subtitle_selection_is_nameable_and_constructible() {
    use freemkv_engine::SubtitleFilter;

    // Both sides named explicitly: the user's own example.
    let split: SubtitleFilter = SubtitleFilter::split(
        freemkv_engine::StreamFilter::Langs(vec!["de".into()]),
        freemkv_engine::StreamFilter::Langs(vec!["en".into()]),
    );
    fn _takes_split(_: &SubtitleFilter) {}
    _takes_split(&split);

    // And a plain filter must still convert, so existing callers are unbroken.
    let from_plain: SubtitleFilter = freemkv_engine::StreamFilter::All.into();
    _takes_split(&from_plain);

    // The forced-aware resolver is reachable by name.
    let _f: fn(
        &libfreemkv::DiscTitle,
        &freemkv_engine::StreamFilter,
        &SubtitleFilter,
    ) -> Result<freemkv_engine::StreamSelection, freemkv_engine::StreamSelError> =
        freemkv_engine::resolve_stream_selection_forced;
}

// KU-E0, keys-upfront-design §8.2: "`Default` for `SweepOptions`, `PatchOptions`".
// Per spec; do not change without a spec citation proving otherwise. It is the
// `..Default` prep ST-E1 and the library server (§12.1) build their literals on.
#[test]
fn sweep_and_patch_options_are_default() {
    fn _is_default<T: Default>() {}
    _is_default::<freemkv_engine::SweepOptions<'static>>();
    _is_default::<freemkv_engine::PatchOptions<'static>>();

    // The §12.1 raw-sweep shape, minus `keys` (a KU-E1 field): a default names
    // nothing to decrypt, resume, or persist. Keys are memory only (§2.1). The
    // Default itself is asserted: no field is set by hand before checking it.
    let s = freemkv_engine::SweepOptions::default();
    assert!(!s.decrypt && !s.resume && !s.skip_on_error);
    assert!(s.batch_sectors.is_none());
    assert!(s.progress.is_none() && s.halt.is_none());
    assert!(s.keys.is_none());

    let p = freemkv_engine::PatchOptions::default();
    assert!(!p.decrypt && !p.full_recovery && !p.reverse);
    assert!(p.block_sectors.is_none() && p.wedged_threshold == 0);
    assert!(p.progress.is_none() && p.halt.is_none() && p.keys.is_none());
}

/// KU-E1 (KU §3.2, §12.2): the engine's key front door, nameable where the server and
/// both shells call it.
#[test]
fn key_front_door_is_nameable() {
    use libfreemkv::keys::{KeyRing, KeyScope};
    type ResolveForRip = fn(
        &libfreemkv::Disc,
        &mut dyn libfreemkv::SectorSource,
        KeyScope,
        &libfreemkv::KeySourceFactory,
        Option<&KeyRing>,
        Option<&libfreemkv::Halt>,
    ) -> Result<KeyRing, libfreemkv::Error>;
    let _: ResolveForRip = freemkv_engine::keys::resolve_for_rip;
    let _: fn(&libfreemkv::Disc, &[usize], freemkv_engine::keys::RipOutput) -> KeyScope =
        freemkv_engine::keys::rip_scope;
    let _: fn(&libfreemkv::Disc, &KeyRing) -> libfreemkv::keys::DecryptStatus =
        freemkv_engine::keys::key_status;
    let _: fn(&freemkv_engine::KeyParams) -> libfreemkv::KeySourceFactory =
        freemkv_engine::key_source_factory;
    let _: fn(
        libfreemkv::DeviceTarget,
        Option<libfreemkv::DriveCredentials>,
        bool,
    ) -> Result<libfreemkv::DiscSession, libfreemkv::Error> = freemkv_engine::open_scan;
    type Sources = Vec<Box<dyn libfreemkv::KeySource>>;
    let _: fn(&freemkv_engine::KeyParamsData) -> Sources = freemkv_engine::KeyParamsData::sources;
    let _: fn(
        libfreemkv::DeviceTarget,
        Sources,
        bool,
        &libfreemkv::Halt,
        &libfreemkv::halt::Liveness,
    ) -> Result<libfreemkv::DiscSession, libfreemkv::Error> = freemkv_engine::open_scan_from;
}

/// KU-E1 (KU §3.2, §12.1): the one image-open API the server calls, and what it returns.
#[test]
fn image_front_door_is_nameable() {
    use freemkv_engine::{ImageSource, KeyInput, OpenImageOptions, OpenedImage};
    use libfreemkv::keys::{KeyRing, KeyScope};
    let _: fn(&ImageSource, OpenImageOptions) -> Result<OpenedImage, libfreemkv::Error> =
        freemkv_engine::open_image_with;
    let _: fn(&ImageSource, &freemkv_engine::KeyParams) -> Result<OpenedImage, libfreemkv::Error> =
        freemkv_engine::open_image;
    let f: libfreemkv::KeySourceFactory = std::sync::Arc::new(Vec::new);
    let set = KeyRing::none();
    for keys in [
        KeyInput::Resolve(f.clone()),
        KeyInput::Known(set.clone()),
        KeyInput::Seeded(f, set),
    ] {
        let opts = OpenImageOptions {
            keys,
            disc: None,
            scope: Some(KeyScope::Titles(vec![0])),
            vid: None,
            halt: Some(libfreemkv::Halt::new()),
        };
        drop(opts);
    }
    fn _fields(o: &OpenedImage) -> (&KeyRing, Option<&libfreemkv::KeySourceFactory>, bool) {
        (&o.keys, o.sources.as_ref(), o.prescanned)
    }
    // A scan an app keeps from its open for the rip.
    let _: fn(
        &ImageSource,
        Option<&libfreemkv::Halt>,
    ) -> Result<freemkv_engine::ImageScan, libfreemkv::Error> = freemkv_engine::ImageScan::scan;
}

/// KU §4.1: a consumer computes and verifies a mapfile `vidfp` with the engine's one
/// fingerprint, `SHA-256("freemkv-vid-fp-v1" ‖ VID)` (a fingerprint, never the VID). The
/// vector is computed independently (Python `hashlib`).
#[test]
fn vid_fingerprint_is_public_and_pinned() {
    let fp: [u8; 32] = freemkv_engine::vid_fingerprint(&[0x5A; 16]);
    let hex: String = fp.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(
        hex,
        "298468a3589bccbcca31adc371cab3c0d1c7914c04a7036575476442ee849700"
    );
}

/// A selection that needs review is a typed error with its candidates, never an empty list.
/// One resolver (and the model's `select`) answers it; the main title never needs review.
#[test]
fn selection_resolvers_return_the_review() {
    use freemkv_engine::{Selection, SelectionModel, SelectionReview, StreamFilter};
    type Resolved = Result<Vec<usize>, SelectionReview>;
    let _: fn(&libfreemkv::Disc, &Selection, &StreamFilter, Option<&str>) -> Resolved =
        freemkv_engine::resolve_selection;
    let _: fn(&SelectionModel<'static>, &Selection, &StreamFilter, Option<&str>) -> Resolved =
        SelectionModel::select;
    let _: fn(&SelectionModel<'static>, &StreamFilter, Option<&str>) -> Option<usize> =
        SelectionModel::main_title;
    let _: fn(SelectionReview) -> libfreemkv::Error = libfreemkv::Error::from;
}

/// The integration guide and the security policy name the current release line, so a front
/// end copying the dependency block builds the APIs the guide documents.
#[test]
fn docs_pin_the_current_release_line() {
    let version = env!("CARGO_PKG_VERSION");
    let line = version.rsplit_once('.').unwrap().0;
    let guide = include_str!("../USING_THE_ENGINE.md");
    for dep in ["freemkv-engine", "libfreemkv"] {
        assert!(
            guide.contains(&format!("{dep} = \"{line}\"")),
            "{dep} {line}"
        );
    }
    let tags: Vec<&str> = guide
        .match_indices("tag = \"v")
        .map(|(at, _)| guide[at + 8..].split('"').next().unwrap())
        .collect();
    assert!(!tags.is_empty(), "the guide pins a tag");
    for tag in &tags {
        assert_eq!(*tag, tags[0], "every tag in the guide agrees");
        assert_eq!(
            tag.rsplit_once('.').map(|(l, _)| l),
            Some(line),
            "a tag on the release line"
        );
    }
    for stale in ["= \"1.7\"", "v1.7.7"] {
        assert!(!guide.contains(stale), "{stale}");
    }
    let policy = include_str!("../SECURITY.md");
    assert!(
        policy.contains(&format!("| {line}.x   | Yes       |")),
        "{line}.x"
    );
    assert!(policy.contains(&format!("Only the current {line}.x line")));
}
