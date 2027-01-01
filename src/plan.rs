//! The engine's one request type and its one entry (pipeline design §2.5, slice 8).
//!
//! A front end (CLI, desktop app, server) only builds a [`Plan`] and renders the [`Sink`]
//! events; [`run`] owns the work: it opens the source, acquires the keys the plan needs,
//! picks the chain from the destination's granularity (a sector image, a folder tree, or
//! PES titles), runs it and reports. No front end decides how a disc is read, keyed or
//! written.
//!
//! [`Plan`] is plain data with public fields; a front end destructures it exhaustively
//! (no `..`), so a field added here fails to compile until every front end handles it.

use crate::job::{Selection, StreamChoice};
use crate::keys::KeyParams;
use crate::multipass::{MultipassOpts, MultipassResult, PassHost};
use crate::recovery::CopyResult;
use crate::sink::{Event, Sink};
use std::path::PathBuf;

/// One rip request: what to read, what to write, and how. Pure data.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Plan {
    /// Input URL: `disc://[device]`, `iso://`, `dir://`, or a container/stream URL.
    pub source: String,
    /// Output URL: `iso://`, `null://`, `dir://`, or a PES sink (`mkv://`, …).
    pub dest: String,
    /// Which titles a title rip reads.
    pub titles: Selection,
    /// Which audio and subtitle streams a title rip keeps. An image run (`iso://`, `null://`)
    /// copies sectors, not streams, but its audio filter picks which `MainMovie` cut the run
    /// measures for `MultipassResult::main_lost_ms` and reports as its progress main title.
    /// A container or stream source takes no choice: it is refused (E9002).
    pub streams: StreamChoice,
    /// Keep the ciphertext (`--raw`, "Keep encrypted"): nothing is decrypted and no key
    /// is acquired. Default decrypts.
    pub raw: bool,
    /// Recover over passes: a sweep that skips past bad sectors, then patch passes over
    /// what it skipped, against the image's mapfile. Orthogonal to `raw`. A null read test starts
    /// over on each run.
    pub multipass: bool,
    /// Where keys are looked up (never the keys themselves): the keydb and key service.
    pub keys: KeyParamsData,
    /// Write into a non-empty folder (`dir://`).
    pub force: bool,
}

/// [`KeyParams`] as plain comparable data, so a [`Plan`] can be compared across front ends.
/// Its `Debug` never prints the bearer token or the service's URL.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct KeyParamsData {
    /// The local keydb (already resolved by the front end), or `None` to skip it.
    pub keydb_path: Option<String>,
    /// The online key service, or `None`.
    pub key_url: Option<String>,
    /// Its bearer token.
    pub key_auth: Option<String>,
    /// Skip the local keydb even when `keydb_path` is set.
    pub online_only: bool,
    /// Not read: a drive's host certificates come from [`Self::sources`], as the keys do. Kept so
    /// that existing front ends compile.
    pub cert_keydb: Option<String>,
}

impl std::fmt::Debug for KeyParamsData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyParamsData")
            .field("keydb_path", &self.keydb_path)
            .field("key_url", &self.key_url.as_ref().map(|_| "<redacted>"))
            .field("key_auth", &self.key_auth.as_ref().map(|_| "<redacted>"))
            .field("online_only", &self.online_only)
            .field("cert_keydb", &self.cert_keydb)
            .finish()
    }
}

impl KeyParamsData {
    /// The key-source parameters.
    pub fn params(&self) -> KeyParams {
        KeyParams {
            keydb_path: self.keydb_path.clone(),
            key_url: self.key_url.clone(),
            key_auth: self.key_auth.clone(),
            online_only: self.online_only,
        }
    }

    /// The configured key sources in order, for the keys and for the drive's host certificates.
    pub fn sources(&self) -> Vec<Box<dyn libfreemkv::KeySource>> {
        crate::keys::key_sources(&self.params())
    }
}

/// What a plan writes, decided by the destination's granularity (sink caps, design X-6).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Output {
    /// A sector image (`iso://`), or the null device (`null://`: a read test).
    Image { path: PathBuf, null: bool },
    /// The disc's decrypted file tree (`dir://`).
    Tree { path: PathBuf },
    /// PES titles into a container or stream sink.
    Titles,
}

impl Plan {
    /// What this plan writes.
    pub fn output(&self) -> Output {
        output_of(&self.source, &self.dest)
    }
}

// What a run from `source` to `dest` writes: the one rule `run` and `preflight` share.
// `null://` from a live drive is a whole-disc read test, not a title mux.
pub(crate) fn output_of(source: &str, dest: &str) -> Output {
    use libfreemkv::StreamUrl as U;
    match libfreemkv::parse_url(dest) {
        U::Iso { path } => Output::Image { path, null: false },
        U::Null if matches!(libfreemkv::parse_url(source), U::Disc { .. }) => Output::Image {
            path: libfreemkv::io::null_device().to_path_buf(),
            null: true,
        },
        U::Dir { path } => Output::Tree { path },
        _ => Output::Titles,
    }
}

/// What [`run`] produced.
#[derive(Debug)]
pub enum Report {
    /// A sector image (or a null read test): the copy's byte accounting, the recovery's
    /// verdict when it ran passes ([`RunWith::passes`]), the scanned disc when the run
    /// opened the source itself (its titles and mapfile locate any loss) and the image path.
    /// A null test's mapfile (`Disc::mapfile_for(path)`) is in a temp folder every null test of
    /// this process shares: read the mapfile and remove it, then the folder with
    /// `std::fs::remove_dir` when no null test is running (never `remove_dir_all`). Two tests at
    /// once of two copies of one disc share one mapfile too, and it is the last writer's.
    Image {
        copy: CopyResult,
        recovery: Option<MultipassResult>,
        disc: Option<Box<libfreemkv::Disc>>,
        path: PathBuf,
        /// What the decrypted image did with its root `AACS` folder (renamed `SCAA`, or kept);
        /// `None` for a raw, null, stopped, wedged, hung or staged copy, or a disc without one.
        names: Option<libfreemkv::whole_disc::DecryptedNames>,
    },
    /// A file tree: per-file accounting.
    Tree { extract: libfreemkv::ExtractResult },
    /// One title muxed into the plan's destination.
    Title { outcome: libfreemkv::MuxOutcome },
}

/// A source the front end already opened, handed to [`run_with`] so the run does not open
/// [`Plan::source`] again (one drive open and scan per rip, KU §3.2).
/// Its keys are [`RunWith::keys`]: the run asks no key source for a held source.
pub enum Held<'a> {
    /// A live drive, opened and scanned: a title run reads it as the session's reader.
    Session(&'a mut libfreemkv::DiscSession),
    /// A scanned disc and its raw reader (a drive, an opened image or folder).
    Disc {
        disc: &'a libfreemkv::Disc,
        reader: &'a mut dyn libfreemkv::SectorSource,
    },
    /// A scanned disc whose reader a [`PassHost`] owns (a recovery with the host's hooks
    /// between the passes).
    Host {
        disc: &'a libfreemkv::Disc,
        host: &'a mut dyn PassHost,
    },
    /// One scanned title over a raw reader (a held drive): a title run muxes it.
    Title {
        reader: Box<dyn libfreemkv::SectorSource>,
        title: Box<libfreemkv::ScannedTitle>,
    },
}

/// How a title run reads and writes, beyond the [`Plan`].
#[derive(Clone, Debug, Default)]
pub struct TitleOptions {
    /// The streams to keep as PIDs the front end already resolved against the title.
    /// `None` resolves [`Plan::streams`] against the scanned title.
    pub selection: Option<libfreemkv::StreamSelection>,
    /// Zero-fill and count a read error instead of failing the title (a live drive).
    pub skip_errors: bool,
    /// A live drive's read batch in sectors; 0 is the drive's detected maximum (an optical
    /// drive's default when the plan names no device).
    pub batch_sectors: u16,
    /// Optional language tag to mark as the default output audio track (`FlagDefault=1`).
    /// `None` keeps the disc's default.
    pub default_audio_language: Option<String>,
}

/// What a front end hands [`run_with`] beside the plan. `Default` holds nothing: the run
/// looks keys up from [`Plan::keys`], opens [`Plan::source`] itself, and reports only
/// through the [`Sink`].
#[derive(Default)]
pub struct RunWith<'a> {
    /// The key sources to ask instead of [`Plan::keys`] (a seeded factory, a test seam). Only a
    /// run that opens the source itself asks any: with [`held`](Self::held) set, none is asked.
    pub sources: Option<libfreemkv::KeySourceFactory>,
    /// The rip's key ring, acquired once up front (KU §2.1): the run reads through it and looks
    /// up no key. A drive the run opens itself may still ask the sources for host certificates.
    /// A [`held`](Self::held) source is read with this ring alone: without it, a run that decrypts
    /// an AACS disc is refused (E7022).
    pub keys: Option<libfreemkv::keys::KeyRing>,
    /// A source the front end already opened.
    pub held: Option<Held<'a>>,
    /// A title run's read and stream options.
    pub title: TitleOptions,
    /// An image run's recovery passes (sweep, patch passes, promotion and the loss gate).
    /// `None` is one pass: a plain copy, or with [`Plan::multipass`] one resumable pass
    /// (sweep, then each re-run patches); a null read test always starts over.
    /// A transport fault that ends the one pass is [`crate::RecoveryEvent::PassDone`] (`wedged`).
    pub passes: Option<MultipassOpts>,
    /// An image run's staged scope (`(lba, sectors)`): the passes read only these sectors.
    pub scope: Option<&'a [(u32, u32)]>,
    /// The front end already holds the image's artifact lock.
    pub locked: bool,
    /// The front end's own stop token, used as the run's halt; the [`Sink`]'s
    /// `should_cancel` still cancels it.
    pub halt: Option<libfreemkv::Halt>,
    /// The front end's own listener for the library's run events, beside the [`Sink`]: a title
    /// run's read progress, skipped sectors and output opening; an image or folder run's
    /// passes.
    pub events: Option<std::sync::Arc<dyn libfreemkv::Events>>,
}

/// Run `plan`, reporting through `sink`; its [`Sink::should_cancel`] stops the run. The
/// key sources come from `plan.keys`.
pub fn run(plan: &Plan, sink: &dyn Sink) -> crate::Result<Report> {
    run_with(plan, RunWith::default(), sink)
}

/// [`run`] with what the front end already holds ([`RunWith`]): its key sources or key
/// ring, an opened source, a title run's options, an image run's passes, its stop token
/// and its own event listener.
pub fn run_with(plan: &Plan, with: RunWith<'_>, sink: &dyn Sink) -> crate::Result<Report> {
    let _awake = crate::KeepAwake::acquire();
    refuse_own_source(plan, sink)?;
    let sources = with
        .sources
        .clone()
        .unwrap_or_else(|| crate::keys::key_source_factory(&plan.keys.params()));
    with_run_halt(sink, with.halt.clone(), |halt| {
        let with = RunWith {
            halt: Some(halt.clone()),
            ..with
        };
        match plan.output() {
            Output::Titles => title(plan, with, &sources, sink),
            Output::Image { path, null } => image(plan, with, &path, null, &sources, halt, sink),
            Output::Tree { path } => tree(plan, with, &path, &sources, halt, sink),
        }
    })
}

// Whether writing `dest` would change what `src` reads: the image itself, or a folder source's
// own root or disc structure, links followed. A file beside that structure is fine.
pub(crate) fn writes_over(src: &std::path::Path, dest: &std::path::Path) -> bool {
    use std::path::Path;
    let id = |p: &Path| libfreemkv::io::artifact_lock::file_identity(p).ok();
    if id(dest).is_some_and(|d| id(src) == Some(d)) {
        return true;
    }
    let (Ok(root), Ok(file)) = (std::fs::canonicalize(src), std::fs::canonicalize(dest)) else {
        return false;
    };
    if !root.is_dir() {
        return false;
    }
    if file == root {
        return true;
    }
    // `dest` as named, its folder resolved: a file in the structure that is itself a link.
    let named = dest.parent().zip(dest.file_name()).and_then(|(up, name)| {
        let up = match up.as_os_str().is_empty() {
            true => Path::new("."),
            false => up,
        };
        std::fs::canonicalize(up).ok().map(|up| up.join(name))
    });
    let linked = disc_folders(&root);
    let inside = |f: &Path| {
        let rest = f.strip_prefix(&root).ok();
        let first = rest.and_then(|rest| rest.components().next());
        first.is_some_and(|c| is_disc_dir(c.as_os_str())) || linked.iter().any(|d| f.starts_with(d))
    };
    inside(&file) || named.is_some_and(|f| inside(&f))
}

// The folders a disc keeps at its root: the same list as libfreemkv's own check of a title
// output (`DISC_FOLDERS` in its mux/pes_output.rs).
fn is_disc_dir(name: &std::ffi::OsStr) -> bool {
    const DISC_DIRS: [&str; 8] = [
        "BDMV",
        "CERTIFICATE",
        "AACS",
        "SCAA",
        "VIDEO_TS",
        "AUDIO_TS",
        "HVDVD_TS",
        "ADV_OBJ",
    ];
    DISC_DIRS.iter().any(|d| name.eq_ignore_ascii_case(d))
}

// Where `root`'s disc folders, and the `STREAM` folder inside them, really are.
fn disc_folders(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    fn real(
        dir: &std::path::Path,
        wanted: impl Fn(&std::ffi::OsStr) -> bool,
    ) -> Vec<std::path::PathBuf> {
        let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
        let named = entries.filter(|e| wanted(&e.file_name()));
        named
            .filter_map(|e| std::fs::canonicalize(e.path()).ok())
            .collect()
    }
    let mut out = real(root, is_disc_dir);
    let streams: Vec<_> = out
        .iter()
        .flat_map(|d| real(d, |name| name.eq_ignore_ascii_case("STREAM")))
        .collect();
    out.extend(streams);
    out
}

// E9002 when the run would write over what it reads: opening the output truncates it.
fn refuse_own_source(plan: &Plan, sink: &dyn Sink) -> crate::Result<()> {
    use libfreemkv::StreamUrl as U;
    let source = match libfreemkv::parse_url(&plan.source) {
        U::Iso { path }
        | U::Dir { path }
        | U::M2ts { path }
        | U::Mkv { path }
        | U::Mp4 { path }
        | U::Mpg { path } => path,
        _ => return Ok(()),
    };
    let dest = match plan.output() {
        Output::Image { path, null: false } | Output::Tree { path } => Some(path),
        Output::Titles => crate::remux::output_file(&plan.dest),
        _ => None,
    };
    if !dest.is_some_and(|d| writes_over(&source, &d)) {
        return Ok(());
    }
    let line = "the output would overwrite the source; nothing was written";
    sink.log(crate::Level::Error, line);
    Err(libfreemkv::Error::StreamUrlInvalid {
        url: plan.dest.clone(),
    })
}

// Run `f` under the run's halt: the front end's own token, or a fresh one. The Sink's
// `should_cancel` cancels it either way, polled by a watcher for the life of the run.
fn with_run_halt<T>(
    sink: &dyn Sink,
    halt: Option<libfreemkv::Halt>,
    f: impl FnOnce(&libfreemkv::Halt) -> T,
) -> T {
    use std::sync::atomic::{AtomicBool, Ordering};
    let Some(halt) = halt else {
        return crate::run::with_cancel_watcher(sink, |flag| {
            f(&libfreemkv::Halt::from_arc(flag.clone()))
        });
    };
    // Ask once before starting: a watcher alone makes cancellation a race the work can win.
    if sink.should_cancel() {
        halt.cancel();
    }
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        let watcher = crate::run::spawn_small(s, "freemkv-run-watch", || {
            while !done.load(Ordering::Acquire) {
                if sink.should_cancel() {
                    halt.cancel();
                    return;
                }
                std::thread::park_timeout(std::time::Duration::from_millis(100));
            }
        });
        let _wake = crate::run::WakeOnDrop(watcher.thread().clone());
        let _signal_done = crate::run::SignalDone(&done);
        f(&halt)
    })
}

// An opened source: the scanned disc, its raw reader, and the keys the run acquired.
struct Opened {
    disc: libfreemkv::Disc,
    reader: Box<dyn libfreemkv::SectorSource>,
    keys: libfreemkv::keys::KeyRing,
}

// Open `plan.source` under `ring`, else acquire the keys of `scope` (none for a raw plan): a
// live drive is scanned under `halt`; an image or folder goes through the one image door.
fn open(
    plan: &Plan,
    scope: libfreemkv::keys::KeyScope,
    ring: Option<&libfreemkv::keys::KeyRing>,
    sources: &libfreemkv::KeySourceFactory,
    halt: &libfreemkv::Halt,
    sink: &dyn Sink,
) -> crate::Result<Opened> {
    sink.event(&Event::Phase { name: "open" });
    match libfreemkv::parse_url(&plan.source) {
        libfreemkv::StreamUrl::Disc { device } => {
            let mut session = open_drive(device, plan, sources, halt)?;
            let device = session.device_path().to_string();
            let disc = session.take_disc().ok_or(libfreemkv::Error::NoStreams)?;
            session.stage_drive_as_reader();
            let mut reader =
                session
                    .take_reader()
                    .ok_or_else(|| libfreemkv::Error::DeviceNotReady {
                        path: device.clone(),
                    })?;
            sink.event(&Event::SourceOpened {
                device: Some(&device),
                disc: &disc,
            });
            let keys = match ring {
                Some(k) => k.clone(),
                None => {
                    let (keys, trace) = crate::keys::resolve_for_rip_traced(
                        &disc,
                        reader.as_mut(),
                        scope.clone(),
                        sources,
                        None,
                        Some(halt),
                    );
                    sink.event(&Event::Keys {
                        trace: &trace,
                        ring: keys.as_ref().ok(),
                    });
                    keys?
                }
            };
            libfreemkv::keys::check_decryptable(&disc, plan.raw, Some(&keys), &scope)?;
            Ok(Opened { disc, reader, keys })
        }
        libfreemkv::StreamUrl::Iso { .. } | libfreemkv::StreamUrl::Dir { .. } => {
            let src = crate::ImageSource::from_url(&plan.source).ok_or_else(|| {
                libfreemkv::Error::StreamUrlInvalid {
                    url: plan.source.clone(),
                }
            })?;
            if let crate::ImageSource::Iso(path) = &src {
                crate::ensure_whole_image(path)?;
            }
            let base = match ring {
                Some(k) => crate::OpenImageOptions::known(k.clone()),
                None => crate::OpenImageOptions::resolve(sources.clone()),
            };
            let opts = crate::OpenImageOptions {
                scope: Some(scope.clone()),
                halt: Some(halt.clone()),
                ..base
            };
            let (opened, trace) = crate::open_image_with_traced(&src, opts);
            if let Ok(o) = &opened {
                sink.event(&Event::SourceOpened {
                    device: None,
                    disc: &o.disc,
                });
            }
            if ring.is_none() {
                sink.event(&Event::Keys {
                    trace: &trace,
                    ring: opened.as_ref().ok().map(|o| &o.keys),
                });
            }
            let opened = opened?;
            libfreemkv::keys::check_decryptable(
                &opened.disc,
                plan.raw,
                Some(&opened.keys),
                &scope,
            )?;
            Ok(Opened {
                disc: opened.disc,
                reader: opened.reader,
                keys: opened.keys,
            })
        }
        _ => Err(libfreemkv::Error::StreamUrlInvalid {
            url: plan.source.clone(),
        }),
    }
}

// Bring up and scan the drive at `device` (autodetect when `None`), locking its tray. Its host
// certificates come from the run's key `sources`.
fn open_drive(
    device: Option<std::path::PathBuf>,
    plan: &Plan,
    sources: &libfreemkv::KeySourceFactory,
    halt: &libfreemkv::Halt,
) -> crate::Result<libfreemkv::DiscSession> {
    let target = device.map_or(
        libfreemkv::DeviceTarget::Autodetect,
        libfreemkv::DeviceTarget::Path,
    );
    let progress = libfreemkv::halt::Liveness::new();
    crate::mux::open_scan_from(target, sources(), plan.raw, halt, &progress)
}

// What the run reads for an image or tree: what the front end holds, or what `open` opened.
enum Source<'a> {
    Held(&'a libfreemkv::Disc, Reading<'a>),
    Opened(Box<Opened>),
}

enum Reading<'a> {
    Reader(&'a mut dyn libfreemkv::SectorSource),
    Host(&'a mut dyn PassHost),
}

// The run's source for a whole-disc output of `scope`: the held one, or `plan.source`
// opened here, under the front end's `ring` when it gave one.
fn whole_source<'a>(
    plan: &Plan,
    held: Option<Held<'a>>,
    scope: libfreemkv::keys::KeyScope,
    ring: Option<&libfreemkv::keys::KeyRing>,
    sources: &libfreemkv::KeySourceFactory,
    halt: &libfreemkv::Halt,
    sink: &dyn Sink,
) -> crate::Result<Source<'a>> {
    match held {
        Some(Held::Disc { disc, reader }) => Ok(Source::Held(disc, Reading::Reader(reader))),
        Some(Held::Host { disc, host }) => Ok(Source::Held(disc, Reading::Host(host))),
        Some(Held::Session(_) | Held::Title { .. }) => Err(libfreemkv::Error::StreamUrlInvalid {
            url: plan.dest.clone(),
        }),
        None => open(plan, scope, ring, sources, halt, sink).map(|o| Source::Opened(Box::new(o))),
    }
}

// The Sink, with each pass report also given to the front end's own listener.
struct Tee<'a> {
    sink: &'a dyn Sink,
    events: Option<std::sync::Arc<dyn libfreemkv::Events>>,
}

impl Sink for Tee<'_> {
    fn log(&self, level: crate::Level, msg: &str) {
        self.sink.log(level, msg)
    }
    fn title_opened(&self, title: &libfreemkv::DiscTitle) {
        self.sink.title_opened(title)
    }
    fn progress(&self, p: &crate::sink::Progress) {
        self.sink.progress(p)
    }
    fn completed(&self, outcome: &crate::Outcome) {
        self.sink.completed(outcome)
    }
    fn event(&self, e: &Event<'_>) {
        if let (Event::Pass(p), Some(own)) = (e, &self.events) {
            own.event(&libfreemkv::Event::Pass(p));
        }
        self.sink.event(e)
    }
    fn should_cancel(&self) -> bool {
        self.sink.should_cancel()
    }
}

// A null read test reads the whole disc each time, so an earlier one's map goes first. Its folder
// is the library's, one per process, and a front end may have removed it: made again, private.
fn fresh_null_map(map: &std::path::Path) -> crate::Result<()> {
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt as _;
        let mut b = std::fs::DirBuilder::new();
        b.mode(0o700);
        b
    };
    #[cfg(not(unix))]
    let builder = std::fs::DirBuilder::new();
    if let Some(folder) = map.parent() {
        // Usually there already; if it cannot be made, creating the map fails and says why.
        if let Err(e) = builder.create(folder)
            && e.kind() == std::io::ErrorKind::AlreadyExists
        {
            private_folder(folder).inspect_err(|_| {
                tracing::warn!(
                    target: "freemkv::engine",
                    "the null test's temp folder is not private to this user"
                );
            })?;
        }
    }
    crate::recovery::stale_mapfile_removed(std::fs::remove_file(map))
}

// A mount that gives every file one owner may refuse the mode or have none to set: the folder
// is as safe as its parent.
#[cfg(unix)]
fn chmod_failed(e: std::io::Error, one_owner: bool) -> std::io::Result<()> {
    if one_owner { Ok(()) } else { Err(e) }
}

// The folder was there already: it must be a real one, and ours to make private.
#[cfg(unix)]
fn private_folder(folder: &std::path::Path) -> crate::Result<()> {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    let io = |e: std::io::Error| libfreemkv::Error::from(e);
    let found = std::fs::symlink_metadata(folder).map_err(io)?;
    if !found.is_dir() {
        return Err(io(std::io::ErrorKind::PermissionDenied.into()));
    }
    // Whether the folder has its parent's owner, on its parent's mount.
    let one_owner = || {
        let parent = folder.parent().and_then(|p| std::fs::metadata(p).ok());
        parent.is_some_and(|p| (p.dev(), p.uid()) == (found.dev(), found.uid()))
    };
    std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o700))
        .or_else(|e| chmod_failed(e, one_owner()))
        .map_err(io)
}

#[cfg(not(unix))]
fn private_folder(_folder: &std::path::Path) -> crate::Result<()> {
    Ok(())
}

// A whole-disc copy (decrypted unless raw) into `path`: one plain pass, one resumable pass
// (`plan.multipass` with no `with.passes`), or the full recovery loop; resumable against
// the image's mapfile.
fn image(
    plan: &Plan,
    with: RunWith<'_>,
    path: &std::path::Path,
    null: bool,
    sources: &libfreemkv::KeySourceFactory,
    halt: &libfreemkv::Halt,
    sink: &dyn Sink,
) -> crate::Result<Report> {
    let scope = if plan.raw {
        libfreemkv::keys::KeyScope::None
    } else {
        libfreemkv::keys::KeyScope::WholeDisc
    };
    let RunWith {
        keys,
        held,
        passes,
        scope: staged,
        locked,
        events,
        ..
    } = with;
    let tee = Tee { sink, events };
    let sink: &dyn Sink = &tee;
    let ring = keys.as_ref().filter(|_| !plan.raw);
    let mut source = whole_source(plan, held, scope, ring, sources, halt, sink)?;
    // The image and its mapfile are held under `<image>.lock` for the whole write (stop
    // design §2.5); a null read test writes nothing to guard.
    let lock = match null || locked {
        true => None,
        false => {
            let mapfile = crate::mapfile_path_for(path);
            Some(libfreemkv::io::ArtifactLock::acquire(
                path,
                &[mapfile.as_path()],
                halt,
            )?)
        }
    };
    sink.event(&Event::Phase { name: "copy" });
    let (disc, mut reading, keys): (&libfreemkv::Disc, Reading<'_>, _) = match &mut source {
        Source::Held(disc, r) => {
            let r = match r {
                Reading::Reader(r) => Reading::Reader(&mut **r),
                Reading::Host(h) => Reading::Host(&mut **h),
            };
            (*disc, r, keys)
        }
        // A raw copy of what the run opened reads with no keys.
        Source::Opened(o) => {
            let keys = keys.or_else(|| (!plan.raw).then(|| o.keys.clone()));
            (&o.disc, Reading::Reader(o.reader.as_mut()), keys)
        }
    };
    if null {
        fresh_null_map(&disc.mapfile_for(path))?;
    }
    let job = crate::Job {
        selection: plan.titles.clone(),
        streams: plan.streams.clone(),
        raw: plan.raw,
        keys,
        ..crate::Job::new(plan.source.clone(), path.display().to_string())
    };
    let eh = crate::EngineHalt::new(halt, None).with_watched_sink(sink);
    let (copied, recovery) = match passes {
        Some(opts) => {
            let r = match &mut reading {
                Reading::Reader(r) => crate::multipass::recover(
                    disc,
                    &mut crate::ReaderHost(&mut **r),
                    path,
                    &job,
                    &opts,
                    staged,
                    sink,
                    &eh,
                ),
                Reading::Host(h) => {
                    crate::multipass::recover(disc, &mut **h, path, &job, &opts, staged, sink, &eh)
                }
            };
            match r {
                Ok(r) => (Ok(recovered_copy(disc.capacity_bytes, &r)), Some(r)),
                Err(e) => (Err(e), None),
            }
        }
        None => {
            let reader: &mut dyn libfreemkv::SectorSource = match &mut reading {
                Reading::Reader(r) => &mut **r,
                Reading::Host(h) => h.reader(),
            };
            let multi = plan.multipass;
            let copied = match staged {
                Some(s) => scoped_pass(disc, reader, path, &job, multi, s, sink, &eh),
                None => {
                    let halts = (&eh, halt);
                    crate::multipass::one_pass(disc, reader, path, &job, multi, sink, halts)
                }
            };
            if let Ok(c) = &copied {
                crate::run::report_wedge(sink, c, &eh);
            }
            (copied, None)
        }
    };
    let names = match &copied {
        Ok(c) if !plan.raw && !null && !eh.output_hung() => {
            image_names(c, recovery.as_ref(), &eh, path, disc)
        }
        _ => None,
    };
    // A hung output's lock is let go, not deleted, as after a Stop.
    let done = matches!(&copied, Ok(r) if r.bytes_good > 0 && !r.halted) && !eh.output_hung();
    if let Some(lock) = lock
        && done
        && let Err(e) = lock.delete()
    {
        tracing::warn!(target: "freemkv::engine", "could not delete the artifact lock: {e}");
    }
    let copy = copied?;
    let disc = match source {
        Source::Opened(o) => Some(Box::new(o.disc)),
        Source::Held(..) => None,
    };
    Ok(Report::Image {
        copy,
        recovery,
        disc,
        path: path.to_path_buf(),
        names,
    })
}

// `one_pass` over a staged `scope`: a sweep of those sectors resuming the image's mapfile,
// or with `multipass` a patch pass once all of them were tried and some can be retried.
#[allow(clippy::too_many_arguments)]
fn scoped_pass(
    disc: &libfreemkv::Disc,
    reader: &mut dyn libfreemkv::SectorSource,
    path: &std::path::Path,
    job: &crate::Job,
    multipass: bool,
    scope: &[(u32, u32)],
    sink: &dyn Sink,
    eh: &crate::EngineHalt<'_>,
) -> crate::Result<CopyResult> {
    use crate::recovery::mapfile::{intersect, merge_byte_ranges};
    let bridge = crate::run::ProgressBridge::new(sink);
    let main_title = crate::multipass::progress_main_title(disc, job);
    let decrypt = crate::multipass::pass_should_decrypt(job.raw);
    let mut ranges = crate::recovery::sector_scope_to_bytes(scope);
    let scope = merge_byte_ranges(&mut ranges);
    let map_path = disc.mapfile_for(path);
    let tried = |m: &crate::Mapfile| {
        use crate::SectorStatus as S;
        let within = |s: &[S]| !intersect(&m.ranges_with(s), &scope).is_empty();
        m.is_raw() == Some(job.raw)
            && !within(&[S::NonTried])
            && within(&[S::NonTrimmed, S::NonScraped])
    };
    // A patch refuses a cut image: the sweep reads its lost part again first.
    let patchable = |m: &crate::Mapfile| {
        let image = crate::recovery::image_state(path, m.total_size());
        tried(m) && image.is_ok_and(|i| !i.is_short())
    };
    if multipass && crate::Mapfile::load(&map_path).is_ok_and(|m| patchable(&m)) {
        let opts = crate::PatchOptions {
            keys: job.keys.clone(),
            ..crate::PatchOptions::for_patch_pass(decrypt, Some(&bridge), None)
        };
        let p =
            crate::recovery::patch_titled(disc, reader, path, &opts, eh, main_title, Some(&scope))?;
        let mut copy = CopyResult::new(
            p.bytes_total,
            p.bytes_good,
            p.bytes_unreadable,
            p.bytes_pending,
            p.bytes_recovered_this_pass,
            p.halted,
        );
        copy.complete = copy.complete
            && eh.blanked() == 0
            && crate::multipass::titles_missing(disc, job, &map_path, sink) == Some(0);
        return Ok(copy);
    }
    let opts = crate::SweepOptions {
        decrypt,
        resume: map_path.try_exists().map_err(libfreemkv::Error::from)?,
        batch_sectors: None,
        skip_on_error: multipass,
        progress: Some(&bridge),
        halt: None,
        keys: job.keys.clone(),
    };
    let mut copy =
        crate::recovery::sweep_titled(disc, reader, path, &opts, Some(scope), eh, main_title)?;
    copy.complete =
        copy.complete && crate::multipass::titles_missing(disc, job, &map_path, sink) == Some(0);
    Ok(copy)
}

// The recovery's bytes as a copy's, no more complete than its own verdict.
fn recovered_copy(total: u64, r: &MultipassResult) -> CopyResult {
    let (good, bad, left) = (r.good_bytes, r.unreadable_bytes, r.pending_bytes);
    let mut copy = CopyResult::new(total, good, bad, left, 0, r.halted);
    copy.complete &= r.complete;
    copy
}

// The disc's decrypted file tree into `path` (every AACS file read through the whole-disc
// key set), through the `dir://` tree sink. A raw tree is refused: ciphertext belongs in `iso://`.
fn tree(
    plan: &Plan,
    with: RunWith<'_>,
    path: &std::path::Path,
    sources: &libfreemkv::KeySourceFactory,
    halt: &libfreemkv::Halt,
    sink: &dyn Sink,
) -> crate::Result<Report> {
    if plan.raw {
        return Err(libfreemkv::Error::DirRawRejected);
    }
    let scope = libfreemkv::keys::KeyScope::WholeDisc;
    let RunWith {
        keys, held, events, ..
    } = with;
    let mut source = whole_source(plan, held, scope, keys.as_ref(), sources, halt, sink)?;
    sink.event(&Event::Phase { name: "extract" });
    let mut out = libfreemkv::io::TreeSink::create(path, plan.force)?;
    type Extracted = crate::Result<libfreemkv::ExtractResult>;
    let extract = crate::run::with_pass_events(sink, events, halt, |ctx| -> Extracted {
        match &mut source {
            Source::Held(disc, r) => {
                let reader: &mut dyn libfreemkv::SectorSource = match r {
                    Reading::Reader(r) => &mut **r,
                    Reading::Host(h) => h.reader(),
                };
                let mut prepared = crate::recovery::whole_disc_decrypting_reader(
                    disc,
                    reader,
                    true,
                    true,
                    Some(halt),
                    keys.as_ref(),
                )?;
                disc.extract_into(&mut prepared, &mut out, ctx)
            }
            Source::Opened(o) => {
                let keys = keys.as_ref().unwrap_or(&o.keys);
                let mut prepared = crate::recovery::whole_disc_decrypting_reader(
                    &o.disc,
                    o.reader.as_mut(),
                    true,
                    true,
                    Some(halt),
                    Some(keys),
                )?;
                o.disc.extract_into(&mut prepared, &mut out, ctx)
            }
        }
    })?;
    Ok(Report::Tree { extract })
}

/// The decrypted image renamed once, after the last pass and under the lock. Never a stopped
/// copy, or one that ended on a wedge (its damage is still retryable). A recovery that went on
/// past a wedge (`AfterWedge::Continue`) drained that pass's consumer and finished, so it is
/// renamed. A disowned consumer still alive in this process may write the image: left as is,
/// reported `Kept { Unexpected }` for an AACS disc.
pub(crate) fn image_names(
    copy: &CopyResult,
    recovery: Option<&MultipassResult>,
    eh: &crate::EngineHalt<'_>,
    path: &std::path::Path,
    disc: &libfreemkv::Disc,
) -> Option<libfreemkv::whole_disc::DecryptedNames> {
    use libfreemkv::whole_disc::{DecryptedNames, NamesKept};
    let wedged = recovery.map_or_else(|| eh.wedged(), |r| r.wedged);
    if copy.halted || recovery.is_some_and(|r| r.halted) || wedged {
        return None;
    }
    if crate::recovery::abandoned_writer_alive(&crate::mapfile_path_for(path)) {
        tracing::warn!(
            target: "freemkv::udf",
            "decrypted-name rename skipped; an abandoned pass may still write the image"
        );
        return disc.aacs.is_some().then_some(DecryptedNames::Kept {
            cause: NamesKept::Unexpected,
        });
    }
    crate::recovery::finish_image_names(path, disc.aacs.is_some())
}

// One title of `plan.source` muxed into `plan.dest`: off a held drive or title, or the
// source opened here (a drive scanned and keyed; an image, folder or container by URL).
fn title(
    plan: &Plan,
    with: RunWith<'_>,
    sources: &libfreemkv::KeySourceFactory,
    sink: &dyn Sink,
) -> crate::Result<Report> {
    let RunWith {
        keys,
        held,
        title: topts,
        halt,
        events,
        ..
    } = with;
    let watch = Watch {
        sink,
        dest: &plan.dest,
        halt,
        events,
    };
    let opts = |idx: usize, title: Option<&libfreemkv::DiscTitle>| {
        let kept = selection(plan, &topts, title, sink)?;
        if let Some(title) = title {
            warn_default_language(topts.default_audio_language.as_deref(), title, &kept, sink);
        }
        Ok::<_, libfreemkv::Error>(libfreemkv::MuxOptions {
            skip_errors: topts.skip_errors,
            batch_sectors: topts.batch_sectors,
            raw: plan.raw,
            selection: kept,
            title_index: idx,
            default_audio_language: crate::streams::canonical_or_raw(
                topts.default_audio_language.as_deref(),
            ),
        })
    };
    let outcome = match held {
        Some(Held::Session(session)) => {
            let disc = session.disc().ok_or(libfreemkv::Error::NoStreams)?;
            let idx = title_index(plan, Some(disc))?;
            let mut mux = opts(idx, disc.titles.get(idx))?;
            if mux.batch_sectors == 0 {
                mux.batch_sectors =
                    libfreemkv::disc::detect_max_batch_sectors(session.device_path());
            }
            let hint = disc.titles.get(idx).map_or(0, |t| t.size_bytes);
            let label = format!("disc title {}", idx + 1);
            session.stage_drive_as_reader();
            let source = libfreemkv::Source::from_session(session);
            watch.mux(&label, hint, |ctx| {
                libfreemkv::mux_with_keys(source, keys.as_ref(), &plan.dest, &mux, ctx)
            })
        }
        Some(Held::Title { reader, title }) => {
            let mut mux = opts(0, Some(&title.title))?;
            if mux.batch_sectors == 0 {
                // A reader names no device: the plan's drive, else the optical default.
                let device = match libfreemkv::parse_url(&plan.source) {
                    libfreemkv::StreamUrl::Disc { device: Some(d) } => d.display().to_string(),
                    _ => String::new(),
                };
                mux.batch_sectors = libfreemkv::disc::detect_max_batch_sectors(&device);
            }
            let hint = title.title.size_bytes;
            let label = format!("disc playlist {}", title.title.playlist);
            let source = libfreemkv::Source::from_reader(reader, *title);
            watch.mux(&label, hint, |ctx| {
                libfreemkv::mux_with_keys(source, keys.as_ref(), &plan.dest, &mux, ctx)
            })
        }
        Some(Held::Disc { .. } | Held::Host { .. }) => {
            return Err(libfreemkv::Error::StreamUrlInvalid {
                url: plan.source.clone(),
            });
        }
        None => match libfreemkv::parse_url(&plan.source) {
            libfreemkv::StreamUrl::Disc { device } => {
                return title_off_drive(plan, device, keys, sources, &topts, &watch);
            }
            _ => {
                let need_keys = keys.is_none() && !plan.raw;
                let need_title = topts.selection.is_none() && !plan.streams.is_all();
                let (idx, found, scanned) =
                    url_source(plan, need_keys, need_title, sources, &watch)?;
                let keys = keys.or(found);
                let mux = opts(idx, scanned.as_ref())?;
                let hint = scanned.as_ref().map_or(0, |t| t.size_bytes);
                watch.mux(&plan.source, hint, |ctx| {
                    libfreemkv::mux_url(&plan.source, keys.as_ref(), &plan.dest, &mux, ctx)
                })
            }
        },
    };
    Ok(Report::Title {
        outcome: outcome.map_err(libfreemkv::Error::from)?,
    })
}

// A title of the drive at `device`, opened, scanned and keyed here (no ring in hand: one
// acquisition over the title).
fn title_off_drive(
    plan: &Plan,
    device: Option<std::path::PathBuf>,
    keys: Option<libfreemkv::keys::KeyRing>,
    sources: &libfreemkv::KeySourceFactory,
    topts: &TitleOptions,
    watch: &Watch<'_>,
) -> crate::Result<Report> {
    let halt = watch.halt.clone().unwrap_or_default();
    watch.sink.event(&Event::Phase { name: "open" });
    let mut session = open_drive(device, plan, sources, &halt)?;
    if let Some(disc) = session.disc() {
        let device = session.device_path().to_string();
        watch.sink.event(&Event::SourceOpened {
            device: Some(&device),
            disc,
        });
    }
    let idx = title_index(plan, session.disc())?;
    let scope = libfreemkv::keys::KeyScope::Titles(vec![idx]);
    // A raw title reads the ciphertext: no key is acquired.
    let keys = match keys {
        Some(k) => Some(k),
        None if plan.raw => None,
        None => {
            let walk = std::sync::Mutex::new(libfreemkv::aacs::trace::ResolutionTrace::new());
            let opts = libfreemkv::keys::AcquireOptions {
                trace: Some(&walk),
                ..Default::default()
            };
            let ctx = crate::run::ctx(&halt);
            let r = session
                .acquire_keys(scope.clone(), sources, opts, &ctx)
                .map(|r| r.keys);
            let trace = walk.into_inner().unwrap_or_else(|e| e.into_inner());
            watch.sink.event(&Event::Keys {
                trace: &trace,
                ring: r.as_ref().ok(),
            });
            Some(r?)
        }
    };
    let disc = session.disc().ok_or(libfreemkv::Error::NoStreams)?;
    libfreemkv::keys::check_decryptable(disc, plan.raw, keys.as_ref(), &scope)?;
    let with = RunWith {
        keys,
        held: Some(Held::Session(&mut session)),
        title: topts.clone(),
        halt: Some(halt),
        events: watch.events.clone(),
        ..RunWith::default()
    };
    title(plan, with, sources, watch.sink)
}

// A URL source's title index, keys and title. An image is opened once under the run's halt by
// the image open itself, a non-explicit selection resolved on that scan, so every selection
// meets the same checks; `mux_url` still re-probes it (libfreemkv takes no opened image).
#[allow(clippy::type_complexity)]
fn url_source(
    plan: &Plan,
    need_keys: bool,
    need_title: bool,
    sources: &libfreemkv::KeySourceFactory,
    watch: &Watch<'_>,
) -> crate::Result<(
    usize,
    Option<libfreemkv::keys::KeyRing>,
    Option<libfreemkv::DiscTitle>,
)> {
    let halt = watch.halt.clone().unwrap_or_default();
    let opening = || watch.sink.event(&Event::Phase { name: "open" });
    let opened_source = |disc: &libfreemkv::Disc| {
        watch
            .sink
            .event(&Event::SourceOpened { device: None, disc })
    };
    let keys_event = |trace: &libfreemkv::aacs::trace::ResolutionTrace, ring| {
        if need_keys {
            watch.sink.event(&Event::Keys { trace, ring });
        }
    };
    let src = match libfreemkv::parse_url(&plan.source) {
        libfreemkv::StreamUrl::Iso { .. } | libfreemkv::StreamUrl::Dir { .. } => {
            crate::ImageSource::from_url(&plan.source).ok_or_else(|| {
                libfreemkv::Error::StreamUrlInvalid {
                    url: plan.source.clone(),
                }
            })?
        }
        libfreemkv::StreamUrl::M2ts { path } if need_keys => {
            let idx = title_index(plan, None)?;
            let (keys, trace) = crate::keys::resolve_loose_clip(&path, sources, Some(&halt));
            keys_event(&trace, keys.as_ref().ok().and_then(Option::as_ref));
            return Ok((idx, keys?, None));
        }
        _ => return Ok((title_index(plan, None)?, None, None)),
    };
    let explicit = match plan.titles {
        crate::Selection::Titles(_) => Some(title_index(plan, None)?),
        _ => None,
    };
    if !need_keys && !need_title {
        // MainMovie keeping every audio is always title 0 (never a review): a run needing
        // neither keys nor a title's streams knows it without a scan, as 1.8.3 did.
        let main_all = matches!(plan.titles, crate::Selection::MainMovie)
            && plan.streams.audio == crate::StreamFilter::All;
        let (idx, scanned) = match explicit {
            Some(idx) => (idx, None),
            None if main_all => (title_index(plan, None)?, None),
            None => {
                opening();
                let (disc, _) = crate::image::scan_image_halted(&src, Some(&halt))?;
                opened_source(&disc);
                (title_index(plan, Some(&disc))?, Some(disc))
            }
        };
        if let Some(unread) = refuse_unstaged(&src, scanned.as_ref(), idx, &halt)? {
            warn_unjudged(unread, watch.sink);
        }
        return Ok((idx, None, None));
    }
    let opts = crate::OpenImageOptions {
        halt: Some(halt.clone()),
        ..crate::OpenImageOptions::resolve(sources.clone())
    };
    opening();
    let probed = crate::image::probe_image(&src, opts).inspect_err(|_| {
        keys_event(&Default::default(), None);
    })?;
    opened_source(probed.disc());
    let idx = match explicit {
        Some(idx) => idx,
        None => title_index(plan, Some(probed.disc())).inspect_err(|_| {
            keys_event(&Default::default(), None);
        })?,
    };
    let count = probed.disc().titles.len();
    if idx >= count {
        keys_event(&Default::default(), None);
        return Err(match count {
            0 => libfreemkv::Error::NoStreams,
            _ => libfreemkv::Error::DiscTitleRange { index: idx, count },
        });
    }
    refuse_unstaged_opened(&src, &probed, idx, &halt, watch.sink).inspect_err(|_| {
        keys_event(&Default::default(), None);
    })?;
    let scope = match need_keys {
        true => libfreemkv::keys::KeyScope::Titles(vec![idx]),
        false => libfreemkv::keys::KeyScope::None,
    };
    let (opened, trace) = probed.key_traced(scope);
    keys_event(&trace, opened.as_ref().ok().map(|o| &o.keys));
    let opened = opened?;
    let title = opened.disc.titles.get(idx).cloned();
    Ok((idx, need_keys.then_some(opened.keys), title))
}

// What kept a title from being judged by its image's mapfile.
enum Unjudged {
    // The mapfile does not load.
    Map(std::io::Error),
    // The mapfile does, but the image cannot be measured against it.
    Image(libfreemkv::Error),
}

// E6022 when `src` is an image that does not hold all of title `idx`, E6015 when it was cut short
// of it. Only an image whose mapfile leaves room for that is scanned (`disc`: the scan in hand);
// what could not be read is handed back for the caller to judge or report.
fn refuse_unstaged(
    src: &crate::ImageSource,
    disc: Option<&libfreemkv::Disc>,
    idx: usize,
    halt: &libfreemkv::Halt,
) -> crate::Result<Option<Unjudged>> {
    let crate::ImageSource::Iso(path) = src else {
        return Ok(None);
    };
    // Read once: a mapfile that stops loading later changes nothing.
    let map = match crate::Mapfile::load(&crate::mapfile_path_for(path)) {
        Ok(map) => map,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Ok(Some(Unjudged::Map(e))),
    };
    match crate::recovery::may_lack_titles(&map, path) {
        Ok(true) => {}
        Ok(false) => return Ok(None),
        Err(e) => return Ok(Some(Unjudged::Image(e))),
    }
    let scanned;
    let disc = match disc {
        Some(disc) => disc,
        None => {
            scanned = crate::image::scan_image_halted(src, Some(halt))?.0;
            &scanned
        }
    };
    match crate::recovery::titles_staged_in(&map, path, disc, &[idx]) {
        // The image's length cannot be read any more: nothing to judge by.
        Err(e @ libfreemkv::Error::IoError { .. }) => Ok(Some(Unjudged::Image(e))),
        judged => judged.map(|()| None),
    }
}

// [`refuse_unstaged`] after the open: a mapfile that stopped loading since is judged by the
// copy the open holds. What still cannot be judged refuses nothing, and is reported.
pub(crate) fn refuse_unstaged_opened(
    src: &crate::ImageSource,
    probed: &crate::image::Probed,
    idx: usize,
    halt: &libfreemkv::Halt,
    sink: &dyn Sink,
) -> crate::Result<()> {
    let mut unread = match refuse_unstaged(src, Some(probed.disc()), idx, halt)? {
        Some(unread) => unread,
        // The open read a mapfile that is gone now.
        None if matches!(src, crate::ImageSource::Iso(_))
            && probed.sidecar().is_some()
            && !crate::mapfile_path_for(src.path()).exists() =>
        {
            Unjudged::Map(std::io::ErrorKind::NotFound.into())
        }
        None => return Ok(()),
    };
    if let Some(map) = probed.sidecar() {
        match crate::recovery::titles_staged_in(map, src.path(), probed.disc(), &[idx]) {
            Err(
                e @ (libfreemkv::Error::ImageScoped { .. }
                | libfreemkv::Error::ImageTruncated { .. }),
            ) => return Err(e),
            Ok(()) => return Ok(()),
            // The open's mapfile is in hand, so it is the image that cannot be measured.
            Err(e @ libfreemkv::Error::IoError { .. }) => unread = Unjudged::Image(e),
            Err(_) => {}
        }
    }
    warn_unjudged(unread, sink);
    Ok(())
}

// A title that could not be judged, after the open or in a run that opens nothing, is not
// refused: say what could not be read, and that sectors the copy never read may be muxed.
fn warn_unjudged(unread: Unjudged, sink: &dyn Sink) {
    let what = match unread {
        Unjudged::Map(e) => {
            let e = crate::image::sidecar_error(e);
            format!("the image's mapfile cannot be read ({e})")
        }
        Unjudged::Image(e) => {
            tracing::warn!(target: "freemkv::engine", error = %e, "image length unreadable; its mapfile was not checked");
            format!("the image's length cannot be read ({e}), so its mapfile was not checked")
        }
    };
    let line = format!("{what}: sectors its copy never read would be muxed as zeros");
    sink.log(crate::Level::Warn, &crate::mux::log_safe(&line));
}

// The one title a title run muxes: `Titles([i])`, else the selection on the scanned disc
// (review E9086; no titles E_NO_STREAMS, as the mux reports it). With no disc, `MainMovie`
// is title 0. Anything naming several titles is not a title run.
fn title_index(plan: &Plan, disc: Option<&libfreemkv::Disc>) -> crate::Result<usize> {
    match (&plan.titles, disc) {
        (crate::Selection::Titles(t), Some(disc)) if t.len() == 1 && t[0] >= disc.titles.len() => {
            Err(match disc.titles.len() {
                0 => libfreemkv::Error::NoStreams,
                count => libfreemkv::Error::DiscTitleRange { index: t[0], count },
            })
        }
        (crate::Selection::Titles(t), _) if t.len() == 1 => Ok(t[0]),
        (crate::Selection::MainMovie, None) => Ok(0),
        (sel, Some(disc))
            if !matches!(sel, crate::Selection::Titles(_)) && disc.titles.is_empty() =>
        {
            Err(libfreemkv::Error::NoStreams)
        }
        (sel, Some(disc)) if !matches!(sel, crate::Selection::Titles(_)) => {
            match crate::resolve_selection(disc, sel, &plan.streams.audio, None)?.as_slice() {
                [one] => Ok(*one),
                _ => Err(libfreemkv::Error::StreamUrlInvalid {
                    url: plan.dest.clone(),
                }),
            }
        }
        _ => Err(libfreemkv::Error::StreamUrlInvalid {
            url: plan.dest.clone(),
        }),
    }
}

// Says when `asked` makes no audio track of `title` the default: the disc's default stays.
pub(crate) fn warn_default_language(
    asked: Option<&str>,
    title: &libfreemkv::DiscTitle,
    kept: &libfreemkv::StreamSelection,
    sink: &dyn Sink,
) {
    let Some(asked) = asked.filter(|&a| crate::streams::canonical_or_raw(Some(a)).is_some()) else {
        return;
    };
    if title.audio_streams().next().is_none()
        || crate::streams::has_main_audio_in(title, &kept.audio, asked)
    {
        return;
    }
    let line = format!("no main audio track in {asked:?}: the disc's default stays");
    sink.log(crate::Level::Warn, &crate::mux::log_safe(&line));
}

// The PIDs a title run keeps: the front end's, else `plan.streams` against the scanned
// title (everything when the plan keeps everything).
fn selection(
    plan: &Plan,
    topts: &TitleOptions,
    title: Option<&libfreemkv::DiscTitle>,
    sink: &dyn Sink,
) -> crate::Result<libfreemkv::StreamSelection> {
    if let Some(sel) = &topts.selection {
        return Ok(sel.clone());
    }
    if plan.streams.is_all() {
        return Ok(libfreemkv::StreamSelection::default());
    }
    let title = title.ok_or_else(|| {
        let line = "choosing streams needs a disc, image or folder source; this source can \
                    only be copied whole";
        sink.log(crate::Level::Error, line);
        libfreemkv::Error::StreamUrlInvalid {
            url: plan.source.clone(),
        }
    })?;
    plan.streams
        .resolve_or_keep(title, sink)
        .map_err(libfreemkv::Error::from)
}

// A title mux's bridge to the front end: the Sink's progress and cancel, its own token and
// event listener.
struct Watch<'a> {
    sink: &'a dyn Sink,
    dest: &'a str,
    halt: Option<libfreemkv::Halt>,
    events: Option<std::sync::Arc<dyn libfreemkv::Events>>,
}

impl Watch<'_> {
    fn mux(
        &self,
        label: &str,
        hint: u64,
        f: impl FnOnce(&libfreemkv::Ctx) -> std::io::Result<libfreemkv::MuxOutcome>,
    ) -> std::io::Result<libfreemkv::MuxOutcome> {
        // The run's token: `run_with`'s watcher already polls this sink into it.
        crate::mux::with_mux_watcher_for(
            self.sink,
            self.dest,
            self.halt.clone(),
            self.halt.is_some(),
            self.events.clone(),
            |ctx| {
                crate::mux::log_mux_start(self.sink, label, self.dest, hint);
                f(ctx)
            },
        )
    }
}

#[cfg(test)]
#[path = "plan_tests.rs"]
mod tests;
