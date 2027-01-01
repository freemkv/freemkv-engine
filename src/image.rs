//! Disc images (`iso://` files and `dir://` extracted trees): the one open path every
//! front-end and the server use. The image is opened once and its keys resolved once, up
//! front, into the rip's in-memory key set (keys-upfront design, KU §3.2, §4.2); no mux
//! of it ever asks a key source.

use crate::image_scan::ImageScan;
use crate::keys::{KeyParams, covers_scope, key_source_factory, log_status, scope_keyed};
use crate::multipass::SECTOR_BYTES;
use crate::recovery::mapfile::{DiscIdentity, Mapfile, check_identity, vid_fingerprint};
use libfreemkv::keys::{KeyRing, KeyScope};
use libfreemkv::{Error, KeySourceFactory};
use std::path::{Path, PathBuf};

/// An image-level source: an ISO file or an extracted disc folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImageSource {
    Iso(PathBuf),
    Dir(PathBuf),
}

impl ImageSource {
    /// A folder is [`ImageSource::Dir`], anything else [`ImageSource::Iso`].
    pub fn from_path(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        if path.is_dir() {
            Self::Dir(path)
        } else {
            Self::Iso(path)
        }
    }

    /// Parse an `iso://` or `dir://` URL; `None` for any other scheme.
    pub fn from_url(url: &str) -> Option<Self> {
        match libfreemkv::parse_url(url) {
            libfreemkv::StreamUrl::Iso { path } => Some(Self::Iso(path)),
            libfreemkv::StreamUrl::Dir { path } => Some(Self::Dir(path)),
            _ => None,
        }
    }

    pub fn path(&self) -> &Path {
        match self {
            Self::Iso(p) | Self::Dir(p) => p,
        }
    }

    /// The `iso://` / `dir://` URL the mux input opens.
    pub fn url(&self) -> String {
        match self {
            Self::Iso(p) => format!("iso://{}", p.display()),
            Self::Dir(p) => format!("dir://{}", p.display()),
        }
    }
}

/// Where an image's keys come from (KU §3.2, §12.1).
pub enum KeyInput {
    /// Resolve here, once, from these sources (CLI/GUI: [`key_source_factory`]).
    Resolve(KeySourceFactory),
    /// A set the caller already holds (the drive's up-front set, FMTS forensic keys
    /// included): used as-is, with no key-service call. Anything it does not cover refuses
    /// (E7022), and so does a scope that reads the forensic clip while its keys are Pending
    /// (E7026).
    Known(KeyRing),
    /// Use the set, and ask the sources only for what it does not cover (e.g. the forensic
    /// anchor it left Pending), with its in-memory VID. A set that covers the scope but holds no
    /// forensic keys stays in use when those cannot be had; [`OpenedImage::trace`] then shows what
    /// was asked.
    Seeded(KeySourceFactory, KeyRing),
}

impl KeyInput {
    // The set the caller holds, if any.
    fn held(&self) -> Option<&KeyRing> {
        match self {
            KeyInput::Known(set) | KeyInput::Seeded(_, set) => Some(set),
            KeyInput::Resolve(_) => None,
        }
    }
}

/// Options for [`open_image_with`].
pub struct OpenImageOptions {
    pub keys: KeyInput,
    /// An already-scanned disc (the drive scan) for an `iso://` image: it is NOT scanned
    /// (J14); a raw reader is opened and checked for capacity and disc hash. A `dir://`
    /// folder is always scanned, so a disc given with one is refused (E7013, caller bug).
    pub disc: Option<libfreemkv::Disc>,
    /// What the rip decrypts. `None`: with [`KeyInput::Known`], all the set was resolved over;
    /// else `Titles([0])` (the MainMovie pick with every audio kept, which is always title 0;
    /// nothing on a disc with no titles). A caller that picks another title (e.g. by audio
    /// language) names it here, or a later mux of it asks the key sources again.
    pub scope: Option<KeyScope>,
    /// An in-memory VID from a drive scan (KU §4.2), checked against the sidecar `vidfp`.
    pub vid: Option<[u8; 16]>,
    /// Stops the open (`Halted`): raised before it, no work is done (a given disc or a held
    /// set included); raised later, it stops the image scan, the resolve and its retry waits.
    pub halt: Option<libfreemkv::Halt>,
}

impl OpenImageOptions {
    /// Resolve here from `sources`; every other option at its default.
    pub fn resolve(sources: KeySourceFactory) -> Self {
        Self::with(KeyInput::Resolve(sources))
    }

    /// Use `set` as-is, with no key-service call.
    pub fn known(set: KeyRing) -> Self {
        Self::with(KeyInput::Known(set))
    }

    /// Use `set`, asking `sources` only for what it lacks.
    pub fn seeded(sources: KeySourceFactory, set: KeyRing) -> Self {
        Self::with(KeyInput::Seeded(sources, set))
    }

    fn with(keys: KeyInput) -> Self {
        Self {
            keys,
            disc: None,
            scope: None,
            vid: None,
            halt: None,
        }
    }
}

/// An opened image with the rip's key set, ready to mux titles from.
pub struct OpenedImage {
    pub source: ImageSource,
    /// The disc: the image's scan, or the caller's scan (`prescanned`).
    pub disc: libfreemkv::Disc,
    /// A raw reader over the image (still open; e.g. for a whole-image copy).
    pub reader: Box<dyn libfreemkv::SectorSource>,
    /// The rip's up-front key set: memory only, never written (KU §2.1).
    pub keys: KeyRing,
    /// The sources, kept only for the one key top-up before the first output byte, of
    /// [`crate::mux_image_titles`] or of a remux; `None` for [`KeyInput::Known`].
    pub sources: Option<KeySourceFactory>,
    /// The disc came from the caller, given or in an unchanged image's [`crate::ImageScan`];
    /// the image was not scanned.
    pub prescanned: bool,
    /// Per-source walk of the key resolution, for a front-end to render.
    pub trace: libfreemkv::aacs::trace::ResolutionTrace,
    /// Label of the key source that keyed the first piece, if any.
    pub won: Option<String>,
    // The VID the caller gave, for a later top-up: memory only.
    vid: Option<[u8; 16]>,
    // The set after `keys_for`'s top-up, and whether `sources` were spent (asked at most once).
    top_up: std::sync::Mutex<TopUp>,
}

impl OpenedImage {
    /// The `input()` options for title `idx`: index, selection and the rip's set. For a
    /// `dir://` or URL mux; an `iso://` title muxes through [`crate::mux_image_titles`],
    /// which never rescans the image.
    pub fn input_options(
        &self,
        idx: usize,
        selection: libfreemkv::StreamSelection,
    ) -> libfreemkv::InputOptions {
        libfreemkv::InputOptions {
            title_index: Some(idx),
            selection,
            keys: Some(self.keys.clone()),
            ..Default::default()
        }
    }
}

/// The one title of a container or stream source (`m2ts://`, `mkv://`, `mp4://`, …) as the
/// library reads it, for `info` and an app's open: its tracks and duration. `keys` opens a
/// loose clip; `halt` stops the open.
pub fn stream_info(
    url: &str,
    keys: Option<libfreemkv::keys::KeyRing>,
    halt: &libfreemkv::Halt,
) -> crate::Result<libfreemkv::DiscTitle> {
    let opts = libfreemkv::InputOptions {
        keys,
        ..Default::default()
    };
    let ctx = libfreemkv::Ctx::new(halt.clone());
    let stream = libfreemkv::input(url, &opts, &ctx)?;
    Ok(stream.info().clone())
}

/// Keyless scan of an image. Every front-end scans with the default
/// [`libfreemkv::ScanOptions`]: an image has no drive to hand credentials to.
pub fn scan_image(
    src: &ImageSource,
) -> crate::Result<(libfreemkv::Disc, Box<dyn libfreemkv::SectorSource>)> {
    scan_image_halted(src, None)
}

// [`scan_image`] stopped by `halt`: a Stop raised before, during or by the end of the scan
// ends it `Halted`, whatever error the stopped scan returned (Stop wins).
pub(crate) fn scan_image_halted(
    src: &ImageSource,
    halt: Option<&libfreemkv::Halt>,
) -> crate::Result<(libfreemkv::Disc, Box<dyn libfreemkv::SectorSource>)> {
    halt.map_or(Ok(()), libfreemkv::Halt::check)?;
    #[cfg(test)]
    scan_hook::fire(scan_hook::At::Start);
    let opts = libfreemkv::ScanOptions {
        halt: halt.cloned(),
        ..Default::default()
    };
    let scanned = match src {
        ImageSource::Iso(p) => libfreemkv::scan_iso(p, opts),
        ImageSource::Dir(p) => libfreemkv::scan_dir(p, opts),
    }
    .map_err(|e| match halt.is_some_and(libfreemkv::Halt::is_cancelled) {
        true => Error::Halted,
        false => e,
    })?;
    #[cfg(test)]
    scan_hook::fire(scan_hook::At::Done);
    halt.map_or(Ok(()), libfreemkv::Halt::check)?;
    Ok(scanned)
}

// A test's view of this thread's image scans: called as each starts and as each completes.
#[cfg(test)]
pub(crate) mod scan_hook {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum At {
        Start,
        Done,
    }

    type Hook = Box<dyn Fn(At)>;

    thread_local! {
        static HOOK: std::cell::RefCell<Option<Hook>> = const { std::cell::RefCell::new(None) };
    }

    pub(crate) fn set(hook: impl Fn(At) + 'static) {
        HOOK.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
    }

    pub(crate) fn clear() {
        HOOK.with(|h| *h.borrow_mut() = None);
    }

    pub(super) fn fire(at: At) {
        HOOK.with(|h| {
            if let Some(hook) = h.borrow().as_ref() {
                hook(at)
            }
        });
    }
}

/// Open an image and resolve its keys from `keys` once (KU §3.2):
/// `open_image_with(src, OpenImageOptions::resolve(key_source_factory(keys)))`.
pub fn open_image(src: &ImageSource, keys: &KeyParams) -> crate::Result<OpenedImage> {
    open_image_with(src, OpenImageOptions::resolve(key_source_factory(keys)))
}

/// The one image-open API (KU §3.2): the disc (scanned, or the caller's), and the rip's
/// key set from `opts.keys`, before any output. The sidecar mapfile, if any, is read for
/// the §4.4 identity and the E7034 rule, and never written.
///
/// E7034 (J11): a piece in scope is Missing, no VID is in hand (`vid`, the disc's, the
/// seed's) and the sidecar has a `vidfp`, so only the disc can supply the key's VID.
pub fn open_image_with(src: &ImageSource, opts: OpenImageOptions) -> crate::Result<OpenedImage> {
    open_image_with_traced(src, opts).0
}

/// [`open_image_with`], also returning the resolve's per-source walk (e.g. "keydb, matched
/// disc, online") on success AND on a refusal: the operator's answer to "why no key". It
/// holds source labels, node outcomes and counts only, never a key, VID or MKB byte.
pub fn open_image_with_traced(
    src: &ImageSource,
    opts: OpenImageOptions,
) -> (
    crate::Result<OpenedImage>,
    libfreemkv::aacs::trace::ResolutionTrace,
) {
    open_scanned(src, opts, None)
}

// [`open_image_with_traced`], with a scan the caller kept of `src` ([`crate::ImageScan::open`]).
pub(crate) fn open_scanned(
    src: &ImageSource,
    opts: OpenImageOptions,
    scan: Option<ImageScan>,
) -> (
    crate::Result<OpenedImage>,
    libfreemkv::aacs::trace::ResolutionTrace,
) {
    traced(|walk| key(probe(src, opts, scan)?, walk))
}

// Run an open with a fresh walk; a refusal is logged with the walk so far.
fn traced(
    open: impl FnOnce(
        &std::sync::Mutex<libfreemkv::aacs::trace::ResolutionTrace>,
    ) -> crate::Result<OpenedImage>,
) -> (
    crate::Result<OpenedImage>,
    libfreemkv::aacs::trace::ResolutionTrace,
) {
    let trace = std::sync::Mutex::new(Default::default());
    let r = open(&trace);
    let trace = trace.into_inner().unwrap_or_else(|e| e.into_inner());
    if let Err(e) = &r {
        tracing::info!(target: "freemkv::keys", error = %e, walk = ?trace.keys, "image open refused");
    }
    (r, trace)
}

/// The first half of [`open_image_with`], for a caller that picks the key scope from the
/// disc (a title run's selection): the sidecar read, the disc scanned under `opts.halt` (or
/// the caller's checked, J14) and its identity checked, before any key is asked.
/// [`Probed::key_traced`] finishes the same open; `opts.scope` is unused.
pub(crate) fn probe_image(src: &ImageSource, opts: OpenImageOptions) -> crate::Result<Probed> {
    let r = probe(src, opts, None);
    if let Err(e) = &r {
        tracing::info!(target: "freemkv::keys", error = %e, "image open refused");
    }
    r
}

/// An image open up to its keys: see [`probe_image`].
pub(crate) struct Probed {
    source: ImageSource,
    sidecar: Option<Mapfile>,
    disc: libfreemkv::Disc,
    reader: Box<dyn libfreemkv::SectorSource>,
    prescanned: bool,
    keys: KeyInput,
    scope: Option<KeyScope>,
    vid: Option<[u8; 16]>,
    vid_in_hand: Option<[u8; 32]>,
    halt: Option<libfreemkv::Halt>,
}

impl Probed {
    /// The sidecar mapfile as the open read it, if the image has one.
    pub(crate) fn sidecar(&self) -> Option<&Mapfile> {
        self.sidecar.as_ref()
    }

    /// The disc the open scanned (or was given).
    pub(crate) fn disc(&self) -> &libfreemkv::Disc {
        &self.disc
    }

    /// The rest of the open: the keys of `scope` from the options' key input, checked against
    /// the sidecar again, with the resolve's walk (as [`open_image_with_traced`]).
    pub(crate) fn key_traced(
        self,
        scope: KeyScope,
    ) -> (
        crate::Result<OpenedImage>,
        libfreemkv::aacs::trace::ResolutionTrace,
    ) {
        let probed = Probed {
            scope: Some(scope),
            ..self
        };
        traced(|walk| key(probed, walk))
    }
}

fn probe(
    src: &ImageSource,
    opts: OpenImageOptions,
    scan: Option<ImageScan>,
) -> crate::Result<Probed> {
    let OpenImageOptions {
        keys,
        disc,
        scope,
        vid,
        halt,
    } = opts;
    // All zeros is no VID, and would hide the one the disc or the seed holds.
    let vid = vid.filter(|v| *v != [0u8; 16]);
    // One rule whether the disc is scanned here or given: a raised halt does no open work.
    halt.as_ref().map_or(Ok(()), libfreemkv::Halt::check)?;
    let sidecar = load_sidecar(src)?;
    let ((disc, reader), prescanned) = match disc {
        Some(_) if matches!(src, ImageSource::Dir(_)) => {
            // J14 holds for `iso://` only: a folder muxes through `input()`, which scans it.
            tracing::error!(
                target: "freemkv::keys",
                "a pre-scanned disc needs an iso:// image; a dir:// folder is always scanned"
            );
            return Err(Error::DecryptFailed);
        }
        Some(disc) => {
            let mut reader = raw_reader(src)?;
            let held = keys.held();
            let in_hand = in_hand_vid_fingerprint(&disc, vid, held);
            let proven = held
                .map(|s| s.proven_key_fingerprints())
                .unwrap_or_default();
            let map = sidecar.as_ref();
            check_prescanned(&disc, reader.as_mut(), map, in_hand, &proven, halt.as_ref())?;
            ((disc, reader), true)
        }
        None => match scan.and_then(ImageScan::reopened) {
            Some(unchanged) => (unchanged, true),
            None => (scan_image_halted(src, halt.as_ref())?, false),
        },
    };
    let vid_in_hand = in_hand_vid_fingerprint(&disc, vid, keys.held());
    if let Some(map) = &sidecar {
        let identity = DiscIdentity {
            vidfp: vid_in_hand,
            proven: Vec::new(),
            ..DiscIdentity::of(&disc, None)
        };
        identity_ok(map, &identity)?;
    }
    Ok(Probed {
        source: src.clone(),
        sidecar,
        disc,
        reader,
        prescanned,
        keys,
        scope,
        vid,
        vid_in_hand,
        halt,
    })
}

// A set for an FMTS disc without forensic keys: its segment table may not have read at the
// drive, and the image may hold it.
fn forensic_unseen(disc: &libfreemkv::Disc, set: &KeyRing) -> bool {
    disc.format == libfreemkv::DiscFormat::Fmts
        && set.status().forensic == libfreemkv::keys::ForensicState::None
}

fn key(
    probed: Probed,
    walk: &std::sync::Mutex<libfreemkv::aacs::trace::ResolutionTrace>,
) -> crate::Result<OpenedImage> {
    let Probed {
        source,
        sidecar,
        disc,
        mut reader,
        prescanned,
        keys,
        scope,
        vid,
        vid_in_hand,
        halt,
    } = probed;
    let scope = scope.unwrap_or_else(|| match &keys {
        KeyInput::Known(set) => held_scope(&disc, set),
        _ => KeyScope::Titles(crate::keys::main_scope(&disc)),
    });
    let scope_log = format!("{scope:?}");
    let halt = halt.as_ref();
    let (set, sources, trace) = match keys {
        KeyInput::Known(set) => (known(&disc, set, &scope)?, None, Default::default()),
        KeyInput::Seeded(f, seed)
            if covers_scope(&seed, &disc, &scope)
                && !seed.forensic_pending()
                && !forensic_unseen(&disc, &seed) =>
        {
            (seed, Some(f), Default::default())
        }
        KeyInput::Seeded(f, seed) => {
            let r = resolve(
                &disc,
                reader.as_mut(),
                &scope,
                &f,
                Some(&seed),
                vid,
                halt,
                walk,
            );
            // A set without forensic keys that covers the scope serves on its own: only those keys
            // were looked for.
            let serves = covers_scope(&seed, &disc, &scope) && forensic_unseen(&disc, &seed);
            let none = match &r {
                Ok(r) => r
                    .keys
                    .forensic_pending()
                    .then_some(libfreemkv::error::E_FMTS_KEY_MISSING),
                Err((Error::Halted, _)) => None,
                Err((e, _)) => Some(e.code()),
            };
            if let Some(code) = none.filter(|_| serves) {
                tracing::warn!(
                    target: "freemkv::keys",
                    code,
                    "no forensic keys from the image; going on with the keys from the drive"
                );
                // What was asked, though the keys in use are the drive's.
                let asked = walk.lock().unwrap_or_else(|e| e.into_inner()).clone();
                (seed, Some(f), asked)
            } else {
                let r = r.map_err(|e| vid_needs_disc(e, vid_in_hand, sidecar.as_ref()))?;
                (r.keys, Some(f), r.trace)
            }
        }
        KeyInput::Resolve(f) => {
            let r = resolve(&disc, reader.as_mut(), &scope, &f, None, vid, halt, walk);
            let r = r.map_err(|e| vid_needs_disc(e, vid_in_hand, sidecar.as_ref()))?;
            (r.keys, Some(f), r.trace)
        }
    };
    if let Some(map) = &sidecar {
        let mut identity = DiscIdentity::of(&disc, Some(&set));
        identity.vidfp = identity.vidfp.or(vid_in_hand);
        identity_ok(map, &identity)?;
    }
    log_status(&set, &scope_log);
    Ok(OpenedImage {
        source,
        won: set.status().origin.map(str::to_string),
        top_up: std::sync::Mutex::new(TopUp::new(set.clone(), &scope)),
        disc,
        reader,
        keys: set,
        sources,
        prescanned,
        trace,
        vid,
    })
}

// An opened image's key state after its top-ups: the held set and the titles it was
// resolved over, whether the one asking top-up made a request, and that top-up's failure.
struct TopUp {
    keys: KeyRing,
    titles: Vec<usize>,
    asked: bool,
    failure: Option<Remembered>,
}

impl TopUp {
    fn new(keys: KeyRing, scope: &KeyScope) -> Self {
        let titles = match scope {
            KeyScope::Titles(v) => v.clone(),
            _ => Vec::new(),
        };
        TopUp {
            keys,
            titles,
            asked: false,
            failure: None,
        }
    }
}

// A top-up's refusal kept to re-raise for a later Missing instead of E7022 (review B1,
// minor 2, KU-E1b): its code and the data of its `E<code>: <data>` form.
struct Remembered {
    code: u16,
    data: String,
    // A key-service failure as itself (they carry no data).
    service: Option<Error>,
    // An OS error's kind and errno: its `E5000: <errno|kind>` text alone rebuilds `Other`.
    io: Option<(std::io::ErrorKind, Option<i32>)>,
}

impl Remembered {
    // Any refusal of a top-up that made a request, but Missing (a later call's own verdict)
    // and a Stop (it belongs to the call that was stopped).
    fn of(e: &Error) -> Option<Self> {
        let missing = matches!(e, Error::NoDiscKey { .. } | Error::WholeDiscKeyMissing);
        if missing || matches!(e, Error::Halted) {
            return None;
        }
        let text = e.to_string();
        let data = crate::parse_error_code(&text)
            .map_or("", |(_, d)| d)
            .to_string();
        let io = match e {
            Error::IoError { source, .. } => Some((source.kind(), source.raw_os_error())),
            _ => None,
        };
        Some(Remembered {
            service: e.key_service_failure(),
            code: e.code(),
            data,
            io,
        })
    }

    // The refusal again, by code: the key service, E7034, the keydb (E8xxx) and the other
    // key refusals; any other kept as an I/O error carrying its `E<code>: <data>` text.
    fn rebuild(&self) -> Error {
        use libfreemkv::error as c;
        if let Some((kind, errno)) = self.io {
            let os = errno.map_or_else(
                || std::io::Error::from(kind),
                std::io::Error::from_raw_os_error,
            );
            return Error::from(os);
        }
        if let Some(e) = self.service.as_ref().and_then(Error::key_service_failure) {
            return e;
        }
        let d = self.data.clone();
        match self.code {
            c::E_AACS_VID_NEEDS_DISC => Error::AacsVidNeedsDisc,
            c::E_FMTS_KEY_MISSING => Error::FmtsKeyMissing,
            c::E_DECRYPT_FAILED => Error::DecryptFailed,
            c::E_KEYDB_CONNECT => Error::KeydbConnect { host: d },
            c::E_KEYDB_HTTP => Error::KeydbHttp {
                status: d.parse().unwrap_or(0),
            },
            c::E_KEYDB_INVALID => Error::KeydbInvalid,
            c::E_KEYDB_WRITE => Error::KeydbWrite { path: d },
            c::E_KEYDB_PARSE => Error::KeydbParse,
            c::E_KEYDB_LOAD => Error::KeydbLoad { path: d },
            c::E_KEYDB_UNSUPPORTED_SCHEME => Error::KeydbUnsupportedScheme { scheme: d },
            c::E_KEYDB_TOO_MANY_REDIRECTS => Error::KeydbTooManyRedirects,
            code => Error::IoError {
                source: std::io::Error::other(format!("E{code}: {d}")),
            },
        }
    }
}

impl OpenedImage {
    /// The key set for muxing `titles` (KU §3.2): the held set when it covers them (a gap
    /// that is only forensic keys left Pending cannot be filled here: the held set), else a
    /// resolve over the held titles plus `titles`, seeded with the held set, before the first
    /// output byte and stopped by `halt`. At most one top-up per opened image asks the
    /// sources, counted once it made a request; later ones use only held keys (0 requests)
    /// and re-raise its source failure or E7034 rather than E7022 (never its Stop). The
    /// lock is held across the top-up's reads: one call at a time. Never re-scans the image.
    pub(crate) fn keys_for(
        &self,
        titles: &[usize],
        halt: Option<&libfreemkv::Halt>,
    ) -> crate::Result<KeyRing> {
        let mut held = self.top_up.lock().unwrap_or_else(|e| e.into_inner());
        if scope_keyed(&held.keys, &self.disc, &KeyScope::Titles(titles.to_vec())) {
            return Ok(held.keys.clone());
        }
        let Some(sources) = &self.sources else {
            return known(
                &self.disc,
                held.keys.clone(),
                &KeyScope::Titles(titles.to_vec()),
            );
        };
        let mut union: Vec<usize> = held.titles.iter().chain(titles).copied().collect();
        union.sort_unstable();
        union.dedup();
        let scope = KeyScope::Titles(union.clone());
        // KU §2.1 invariant 4: at most one top-up per opened image asks the key sources.
        let ask = !held.asked;
        let no_sources: KeySourceFactory = std::sync::Arc::new(Vec::new);
        let factory = if ask { sources } else { &no_sources };
        let mut reader = raw_reader(&self.source)?;
        let vid_in_hand = in_hand_vid_fingerprint(&self.disc, self.vid, Some(&held.keys));
        let walk = std::sync::Mutex::new(Default::default());
        let seed = Some(&held.keys);
        let r = resolve(
            &self.disc,
            reader.as_mut(),
            &scope,
            factory,
            seed,
            self.vid,
            halt,
            &walk,
        );
        let walk = walk.into_inner().unwrap_or_else(|e| e.into_inner());
        let requested = ask && !walk.keys.is_empty();
        held.asked |= requested;
        match r {
            Ok(k) => {
                log_status(&k.keys, &format!("{scope:?}"));
                held.keys = k.keys.clone();
                held.titles = union;
                Ok(k.keys)
            }
            Err((e, help)) => {
                tracing::info!(target: "freemkv::keys", error = %e, walk = ?walk.keys, "top-up refused");
                let missing = matches!(e, Error::NoDiscKey { .. } | Error::WholeDiscKeyMissing);
                if let (false, true, Some(kept)) = (ask, missing, &held.failure) {
                    return Err(kept.rebuild());
                }
                // Only a Missing can become E7034 by the sidecar; any other refusal stays itself.
                let e = if missing {
                    // An unreadable sidecar leaves the refusal as it is, never replaces it.
                    let sidecar = load_sidecar(&self.source).ok().flatten();
                    vid_needs_disc((e, help), vid_in_hand, sidecar.as_ref())
                } else {
                    e
                };
                if requested {
                    held.failure = Remembered::of(&e);
                }
                Err(e)
            }
        }
    }
}

#[cfg(test)]
impl OpenedImage {
    // An opened `iso` over `disc` holding `keys`, as `open_image_with` builds it (tests of
    // states a file image cannot produce, e.g. forensic keys left Pending at the drive).
    pub(crate) fn for_test(
        iso: &Path,
        disc: libfreemkv::Disc,
        keys: KeyRing,
        sources: Option<KeySourceFactory>,
        titles: Vec<usize>,
    ) -> Self {
        OpenedImage {
            source: ImageSource::Iso(iso.to_path_buf()),
            disc,
            reader: raw_reader(&ImageSource::Iso(iso.to_path_buf())).unwrap(),
            top_up: std::sync::Mutex::new(TopUp::new(keys.clone(), &KeyScope::Titles(titles))),
            keys,
            sources,
            prescanned: true,
            trace: Default::default(),
            won: None,
            vid: None,
        }
    }
}

// A raw reader over the image, for a caller-scanned disc (no scan).
pub(crate) fn raw_reader(src: &ImageSource) -> crate::Result<Box<dyn libfreemkv::SectorSource>> {
    Ok(match src {
        ImageSource::Iso(p) => Box::new(libfreemkv::FileSectorSource::open(p)?),
        ImageSource::Dir(p) => Box::new(libfreemkv::DirImage::open(p)?),
    })
}

// KU §3.2: a pre-scanned disc must be this image's: capacity equal, and its disc hash that of
// a key file in the image. A key file the sidecar marks unread is left to the §4.4 identity,
// if the sidecar identifies the disc; else refused.
fn check_prescanned(
    disc: &libfreemkv::Disc,
    reader: &mut dyn libfreemkv::SectorSource,
    sidecar: Option<&Mapfile>,
    vid_in_hand: Option<[u8; 32]>,
    proven: &[[u8; 8]],
    halt: Option<&libfreemkv::Halt>,
) -> crate::Result<()> {
    let have = reader.capacity_sectors();
    if have < disc.capacity_sectors {
        return Err(Error::ImageTruncated {
            have: have as u64 * SECTOR_BYTES,
            want: disc.capacity_sectors as u64 * SECTOR_BYTES,
        });
    }
    let norm = |h: &str| libfreemkv::hex::strip_hex_prefix(h).to_ascii_lowercase();
    // The AACS disc hash: a disc with no AACS state (DVD, clear BD) has none, and is not
    // compared on a key file it does not have.
    let disc_hash = disc.intrinsic_id().map(norm);
    // One UDF parse serves both reads. An OS error reading the image is that error, never
    // "a different disc"; a key file the image does not hold (or zeroed metadata) is.
    let fs = not_os_error(libfreemkv::read_filesystem(reader))?;
    let unread = key_file_unread(sidecar, fs.as_ref(), reader)?;
    // Any key file with the scan's hash is this disc's: which one it hashed depends on the
    // disc (an HD DVD's playlist, an unreadable primary).
    let (mut checked, mut named) = (false, false);
    if let (Some(fs), Some(want)) = (&fs, &disc_hash) {
        for path in key_files(fs) {
            halt.map_or(Ok(()), libfreemkv::Halt::check)?;
            let Some(data) = not_os_error(fs.read_file(reader, &path))? else {
                continue;
            };
            checked = true;
            let hash = libfreemkv::aacs::inf::disc_hash(&data);
            if norm(&libfreemkv::aacs::inf::disc_hash_hex(&hash)) == *want {
                named = true;
                break;
            }
        }
    }
    let hash_ok = disc_hash.is_none()
        || named
        || (unread && sidecar.is_some_and(|m| identifies(m, vid_in_hand, proven)));
    if have != disc.capacity_sectors || !hash_ok {
        tracing::warn!(
            target: "freemkv::keys",
            image_sectors = have,
            disc_sectors = disc.capacity_sectors,
            hash_checked = checked,
            "the image is not the pre-scanned disc's"
        );
        return Err(Error::MapfileInvalid {
            kind: "disc-mismatch",
        });
    }
    Ok(())
}

// Whether `map` can stand in for the key-file hash (§4.4): a disc hash; a `vidfp` with a VID
// in hand to compare; or legacy key fingerprints one of the set's proven keys matches.
fn identifies(map: &Mapfile, vid_in_hand: Option<[u8; 32]>, proven: &[[u8; 8]]) -> bool {
    let legacy = map.legacy_key_fingerprints();
    map.disc_hash().is_some()
        || (map.vid_fingerprint().is_some() && vid_in_hand.is_some())
        || legacy.iter().any(|f| proven.contains(f))
}

// Every file the scan may have hashed: the BD/UHD key file and its copies, in `AACS` or the
// `SCAA` a decrypted image has instead, then an HD DVD's `VTKF*.AACS` in any root folder.
fn key_files(fs: &libfreemkv::UdfFs) -> Vec<String> {
    use libfreemkv::aacs as a;
    let fixed = [
        a::PATH_UNIT_KEY_RO,
        a::PATH_UNIT_KEY_RO_DECRYPTED,
        a::PATH_UNIT_KEY_RO_DUPLICATE,
    ];
    let mut files: Vec<String> = fixed.iter().map(|p| p.to_string()).collect();
    files.extend(fixed.iter().map(|p| p.replacen("/AACS/", "/SCAA/", 1)));
    // A title key file is 2480 bytes (HD_VTKF_SIZE), and its name has three digits.
    const MAX_VTKF_BYTES: u64 = 64 * 1024;
    const MAX_VTKF_FILES: usize = 1000;
    let folders = fs.root.entries.iter().filter(|e| e.is_dir);
    let title_keys = folders.flat_map(|dir| {
        let keys = dir.entries.iter().filter(|file| {
            let name = file.name.to_ascii_uppercase();
            let named = name.starts_with("VTKF") && name.ends_with(".AACS");
            !file.is_dir && named && file.size <= MAX_VTKF_BYTES
        });
        keys.map(move |file| format!("/{}/{}", dir.name, file.name))
    });
    files.extend(title_keys.take(MAX_VTKF_FILES));
    files
}

// `Ok(None)` for a read that failed on the image's contents; an OS error stays an error.
fn not_os_error<T>(r: crate::Result<T>) -> crate::Result<Option<T>> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(e @ Error::IoError { .. }) => Err(e),
        Err(_) => Ok(None),
    }
}

// Whether the sidecar marks any sector of a key file not read (a sweep zero-fills those): the
// first BD/UHD key file present, or any `VTKF`. If the UDF locates none, any sector so marked.
fn key_file_unread(
    map: Option<&Mapfile>,
    fs: Option<&libfreemkv::UdfFs>,
    reader: &mut dyn libfreemkv::SectorSource,
) -> crate::Result<bool> {
    use crate::SectorStatus as S;
    let Some(map) = map else {
        return Ok(false);
    };
    let unread = map.ranges_with(&[S::NonTried, S::NonTrimmed, S::NonScraped, S::Unreadable]);
    let mut located = false;
    if let Some(fs) = fs {
        for path in key_files(fs) {
            let Some(extents) = not_os_error(fs.file_extents(reader, &path))? else {
                continue;
            };
            located = true;
            let file: Vec<(u64, u64)> = extents
                .iter()
                .map(|&(s, n)| (s as u64 * SECTOR_BYTES, n as u64 * SECTOR_BYTES))
                .collect();
            if !crate::recovery::mapfile::intersect(&unread, &file).is_empty() {
                return Ok(true);
            }
            // A BD/UHD key file read whole decides: its other copies hold the same bytes.
            if !path.to_ascii_uppercase().ends_with(".AACS") {
                return Ok(false);
            }
        }
    }
    Ok(!located && !unread.is_empty())
}

// The image's sidecar mapfile, read-only. Absent is no identity; an unparseable one is
// refused (MapfileInvalid, judgement 6), and one that cannot be read is an I/O error.
pub(crate) fn load_sidecar(src: &ImageSource) -> crate::Result<Option<Mapfile>> {
    let path = crate::mapfile_path_for(src.path());
    match Mapfile::load(&path) {
        Ok(map) => Ok(Some(map)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(sidecar_error(e)),
    }
}

// A sidecar mapfile's load error as its code.
pub(crate) fn sidecar_error(e: std::io::Error) -> Error {
    tracing::warn!(target: "freemkv::keys", error = %e, "sidecar mapfile unreadable");
    let parse = e.kind() == std::io::ErrorKind::InvalidData;
    match Error::from(e) {
        invalid @ Error::MapfileInvalid { .. } => invalid,
        _ if parse => Error::MapfileInvalid { kind: "sidecar" },
        io => io,
    }
}

// The fingerprint of the VID in hand: the caller's, the scanned disc's, else the seed's.
fn in_hand_vid_fingerprint(
    disc: &libfreemkv::Disc,
    vid: Option<[u8; 16]>,
    seed: Option<&KeyRing>,
) -> Option<[u8; 32]> {
    vid.filter(|v| *v != [0u8; 16])
        .or(disc.aacs_volume_id())
        .map(|v| vid_fingerprint(&v))
        .or_else(|| seed.and_then(|s| s.vid_fingerprint()))
}

fn identity_ok(map: &Mapfile, identity: &DiscIdentity) -> crate::Result<()> {
    check_identity(map, identity).map_err(|_| Error::MapfileInvalid {
        kind: "disc-mismatch",
    })
}

// What a `Known` set opens for when the caller names no scope: all it was resolved over, as no
// request can add to it. One without AACS keys "covers" everything, and one may cover no title:
// both get the default, which `known` then judges.
fn held_scope(disc: &libfreemkv::Disc, set: &KeyRing) -> KeyScope {
    if set.is_aacs() {
        if set.covers(&KeyScope::WholeDisc) {
            return KeyScope::WholeDisc;
        }
        let titles: Vec<usize> = (0..disc.titles.len())
            .filter(|&t| set.covers(&KeyScope::Titles(vec![t])))
            .collect();
        if !titles.is_empty() {
            return KeyScope::Titles(titles);
        }
    }
    KeyScope::Titles(crate::keys::main_scope(disc))
}

// KU §3.2 `Known`: the set as-is; what it does not cover refuses, with no request.
fn known(disc: &libfreemkv::Disc, set: KeyRing, scope: &KeyScope) -> crate::Result<KeyRing> {
    if !set.is_for(&disc.media_id()) {
        tracing::error!(target: "freemkv::keys", "a Known key set for another disc (caller bug)");
        return Err(Error::DecryptFailed);
    }
    if !scope_keyed(&set, disc, scope) {
        return Err(Error::NoDiscKey {
            disc_hash: disc.intrinsic_id().map_or_else(String::new, |h| {
                libfreemkv::hex::strip_hex_prefix(h).to_string()
            }),
        });
    }
    // As preflight and the readers judge it: only content in the forensic clip needs those keys.
    if set.forensic_pending() {
        libfreemkv::keys::check_decryptable(disc, false, Some(&set), scope)?;
    }
    Ok(set)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve(
    disc: &libfreemkv::Disc,
    reader: &mut dyn libfreemkv::SectorSource,
    scope: &KeyScope,
    sources: &KeySourceFactory,
    seed: Option<&KeyRing>,
    vid: Option<[u8; 16]>,
    halt: Option<&libfreemkv::Halt>,
    walk: &std::sync::Mutex<libfreemkv::aacs::trace::ResolutionTrace>,
) -> Result<libfreemkv::keys::KeyResolution, (Error, bool)> {
    let req = crate::keys::Acquire {
        seed,
        vid,
        halt,
        progress: None,
    };
    crate::keys::acquire(disc, reader, scope, sources, req, walk)
}

/// KU §4.2 J11, J23: a Missing piece (E7022/E7032) becomes E7034 when no VID is in hand,
/// the sidecar has a `vidfp`, and `resolve` found that the VID would help (a Km path or a
/// VID-consuming source): only then could the disc's VID derive the key ("Kvu = AES-G(Km,
/// IDv)", KS-16), read only from the disc (KS-29). Any other error is unchanged.
pub(crate) fn vid_needs_disc(
    (e, vid_would_help): (Error, bool),
    vid_in_hand: Option<[u8; 32]>,
    sidecar: Option<&Mapfile>,
) -> Error {
    let missing = matches!(e, Error::NoDiscKey { .. } | Error::WholeDiscKeyMissing);
    let disc_has_vid = sidecar.is_some_and(|m| m.vid_fingerprint().is_some());
    if missing && vid_in_hand.is_none() && disc_has_vid && vid_would_help {
        tracing::info!(
            target: "freemkv::keys",
            code = libfreemkv::error::E_AACS_VID_NEEDS_DISC,
            "keys need the disc's Volume ID: insert the disc (its scan only)"
        );
        return Error::AacsVidNeedsDisc;
    }
    e
}

/// The numeric code of a libfreemkv error that went through `io::Error`, or
/// `None` when it carries none (an OS error, a front-end's own message).
/// [`libfreemkv::error_code`], re-exported so a front-end needs only the engine.
pub fn error_code(e: &std::io::Error) -> Option<u16> {
    libfreemkv::error_code(e)
}

/// Split a libfreemkv error's display form, `E<code>` or `E<code>: <data>`,
/// into the code and its (trimmed) data. The code reads as [`error_code`]
/// reads it: one wider than `u16` is no libfreemkv code (`None`).
pub fn parse_error_code(s: &str) -> Option<(u16, &str)> {
    let rest = s.strip_prefix('E')?;
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    let code = rest[..end].parse::<u16>().ok()?;
    let data = rest[end..].strip_prefix(':').map_or("", str::trim);
    Some((code, data))
}

#[cfg(test)]
#[path = "image_tests.rs"]
mod tests;
