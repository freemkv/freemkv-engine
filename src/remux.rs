//! Muxing titles out of an opened image, verifying the MKV that comes out, and
//! the verified in-place remux a library runs when the engine improves.
//!
//! Stop (design v5 §4.2, §4.4): `Sink::should_cancel` stays a first-class cancel input,
//! and the additive `_with` entries add an op token; either cancels every wait here (the
//! mux, the `<target>.lock` wait, the durable sync and verify). Sync and verify report
//! real progress as `Sink::progress` passes `"sync"` / `"verify"` (§4.5, T12b, T30).

use crate::engine_halt::{EngineHalt, HaltSink};
use crate::image::{ImageSource, OpenImageOptions, OpenedImage, probe_image};
use crate::job::{StreamChoice, StreamFilter};
use crate::keys::{KeyParams, key_source_factory};
use crate::mux::{
    RipOutcome, TitleResult, classify_title_error, mux_iso_title, mux_title, run_titles,
};
use crate::sink::{Event, Level, Sink};
use libfreemkv::halt::{Stall, StallTimer, WAIT_SLICE};
use libfreemkv::io::ArtifactLock;
use libfreemkv::keys::{KeyRing, KeyScope};
use libfreemkv::{Halt, RemuxVerifyKind};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Sectors per image mux read: 3 MiB, a whole number of 3-sector AACS units. libfreemkv keeps
/// three batches in flight, so this sets the mux's read-buffer RAM (about 9 MiB; 16 MiB
/// batches held 48 MiB). A sequential file read gets OS readahead, so larger gains nothing.
/// It is libfreemkv's own batch, which an `iso://` title run always reads with.
pub const DEFAULT_MUX_BATCH_SECTORS: u16 = libfreemkv::mux::resolve::ISO_MUX_BATCH_SECTORS;

/// The mux options every front-end rips with; `raw` passes ciphertext through.
pub fn mux_options(raw: bool) -> libfreemkv::MuxOptions {
    mux_options_batched(raw, DEFAULT_MUX_BATCH_SECTORS)
}

/// [`mux_options`] reading an ISO `batch_sectors` at a time (rounded down to whole AACS
/// units, at least one), to trade read-buffer RAM for batch size. A `dir://` folder always
/// reads libfreemkv's own batch.
pub fn mux_options_batched(raw: bool, batch_sectors: u16) -> libfreemkv::MuxOptions {
    libfreemkv::MuxOptions {
        skip_errors: false,
        batch_sectors: (batch_sectors / 3).max(1) * 3,
        raw,
        // Per title from `MuxPlan::streams` (an `iso://` title) or `InputOptions` (`dir://`).
        selection: libfreemkv::StreamSelection::default(),
        title_index: 0,
        default_audio_language: None,
    }
}

/// Which titles of an opened image to mux, and how.
pub struct MuxPlan {
    /// 0-based title indices, in mux order (see [`crate::resolve_selection`]).
    pub titles: Vec<usize>,
    /// The user named these titles: a stub among them is fatal, not skipped.
    pub explicit_selection: bool,
    /// Per-title stream selection; a title not listed keeps every stream.
    pub streams: Vec<(usize, libfreemkv::StreamSelection)>,
    pub mux: libfreemkv::MuxOptions,
}

impl MuxPlan {
    /// Every stream of `titles`, decrypted, with the default options.
    pub fn new(titles: Vec<usize>) -> Self {
        Self {
            titles,
            explicit_selection: false,
            streams: Vec::new(),
            mux: mux_options(false),
        }
    }

    fn selection_for(&self, idx: usize) -> libfreemkv::StreamSelection {
        self.streams
            .iter()
            .find(|(i, _)| *i == idx)
            .map(|(_, s)| s.clone())
            .unwrap_or_default()
    }
}

/// Mux `plan.titles` out of `opened`, title `idx` into the sink URL `dest(idx)`, under the
/// [`run_titles`] loop policy, each bracketed by [`Event::TitleStart`] / [`Event::TitleDone`].
/// A title that fails or stops removes its file sink's path only while that is still the
/// regular file its mux opened (identity read from its handle): a symlink, a folder sink, or
/// a file put there after the open stays, except one swapped in between the check and the
/// unlink, or, on FAT/exFAT/NFS (another client unlinking the open file), one reusing an ID.
///
/// Keys (KU §3.2): `opened.keys`, or ONE resolve over the plan's titles seeded with it before
/// any output. Title `idx` is `opened.disc.titles[idx]`; only a folder is scanned again (J14).
pub fn mux_image_titles(
    opened: &OpenedImage,
    plan: &MuxPlan,
    dest: &dyn Fn(usize) -> String,
    sink: &dyn Sink,
) -> RipOutcome {
    mux_image_titles_with(opened, plan, dest, sink, &Halt::new())
}

/// [`mux_image_titles`] under the op token `halt` (stop design v5 §4.2): the token and
/// [`Sink::should_cancel`] each stop the rip.
pub fn mux_image_titles_with(
    opened: &OpenedImage,
    plan: &MuxPlan,
    dest: &dyn Fn(usize) -> String,
    sink: &dyn Sink,
    halt: &Halt,
) -> RipOutcome {
    mux_image_titles_then(opened, plan, dest, sink, halt, |muxed| muxed)
}

// `mux_image_titles_with`, each title's real mux result passed through `then`: the identity,
// but a test's `then` can fail a mux after its output opened.
fn mux_image_titles_then(
    opened: &OpenedImage,
    plan: &MuxPlan,
    dest: &dyn Fn(usize) -> String,
    sink: &dyn Sink,
    halt: &Halt,
    then: impl Fn(io::Result<libfreemkv::MuxOutcome>) -> io::Result<libfreemkv::MuxOutcome>,
) -> RipOutcome {
    let _awake = crate::KeepAwake::acquire();
    let halt = EngineHalt::new(halt, None).with_sink(sink);
    let sink = &HaltSink {
        inner: sink,
        halt: &halt,
    };
    // A raw mux reads the ciphertext: no key is asked for or needed.
    let keys = match plan.mux.raw {
        true => Ok(opened.keys.clone()),
        false => halt.linked(|h| opened.keys_for(&plan.titles, Some(h))),
    };
    let keys = match keys {
        Ok(keys) => keys,
        Err(e) => return refused_up_front(e, plan, dest, sink),
    };
    mux_titles(plan, dest, sink, &halt, |idx, selection, dest, watch| {
        let over = |d: PathBuf| crate::plan::writes_over(opened.source.path(), &d);
        if output_file(dest).is_some_and(over) {
            let url = dest.to_string();
            return Err(libfreemkv::Error::StreamUrlInvalid { url }.into());
        }
        then(mux_opened_title(
            opened, &keys, idx, selection, dest, &plan.mux, watch,
        ))
    })
}

// The title loop of `mux_image_titles_with`, each title muxed by `mux` into the sink it is
// given (the title's watch, which notes the output opening).
fn mux_titles(
    plan: &MuxPlan,
    dest: &dyn Fn(usize) -> String,
    sink: &dyn Sink,
    halt: &EngineHalt<'_>,
    mux: impl Fn(
        usize,
        libfreemkv::StreamSelection,
        &str,
        &dyn Sink,
    ) -> io::Result<libfreemkv::MuxOutcome>,
) -> RipOutcome {
    run_titles(&plan.titles, plan.explicit_selection, sink, |idx| {
        let dest = dest(idx);
        sink.event(&Event::TitleStart { idx, dest: &dest });
        let watch = OpenedWatch::new(sink, &dest);
        let result = mux(idx, plan.selection_for(idx), &dest, &watch);
        let result = result.and_then(|outcome| finished(outcome, idx, halt));
        let left = match result.is_err().then(|| watch.still_opened()) {
            Some(Ok(Some(path))) => std::fs::remove_file(path).err().map(|e| ("removed", e)),
            Some(Err(e)) => Some(("checked", e)),
            _ => None,
        };
        if let (Some((what, e)), Some(path)) = (left, watch.path.as_deref()) {
            let line = format!(
                "title {} is incomplete and its file could not be {what}: {}: {e}",
                idx + 1,
                path.display()
            );
            sink.log(Level::Warn, &crate::mux::log_safe(&line));
        }
        sink.event(&Event::TitleDone {
            idx,
            dest: &dest,
            result: result.as_ref(),
        });
        result.map(|_| ())
    })
}

// An incomplete mux is never a written title: Halted after a Stop, else E9078 (1-based).
fn finished(
    outcome: libfreemkv::MuxOutcome,
    idx: usize,
    halt: &EngineHalt<'_>,
) -> io::Result<libfreemkv::MuxOutcome> {
    if outcome.completed {
        return Ok(outcome);
    }
    Err(if outcome.halted || halt.is_cancelled() {
        libfreemkv::Error::Halted.into()
    } else {
        libfreemkv::Error::MuxIncomplete { title: idx + 1 }.into()
    })
}

// The file a title's sink URL writes: a file sink's path; none for a network, stdio or null
// sink, or a folder (ending in `/`).
pub(crate) fn output_file(dest: &str) -> Option<PathBuf> {
    use libfreemkv::StreamUrl as U;
    match libfreemkv::parse_url(dest) {
        _ if dest.ends_with('/') => None,
        U::Mkv { path }
        | U::M2ts { path }
        | U::Mp4 { path }
        | U::Mpg { path }
        | U::Fvi { path }
        | U::Chapters { path }
        | U::Json { path } => Some(path),
        _ => None,
    }
}

// A title's sink that notes the identity of the file the mux opened, as `Event::OutputOpened`
// reports it from the mux's own handle (no path I/O here): the run's evidence of its own file.
struct OpenedWatch<'a> {
    inner: &'a dyn Sink,
    path: Option<PathBuf>,
    opened: std::sync::OnceLock<Option<(u64, u64)>>,
}

impl<'a> OpenedWatch<'a> {
    fn new(inner: &'a dyn Sink, dest: &str) -> Self {
        OpenedWatch {
            inner,
            path: output_file(dest),
            opened: std::sync::OnceLock::new(),
        }
    }

    // The destination, if it is still the regular file the mux opened (never a symlink, whose
    // unlink would remove the link, not the file): same identity. No identity: none. An error:
    // it may be there, and could not be looked at.
    fn still_opened(&self) -> io::Result<Option<&Path>> {
        let (Some(path), Some(Some(opened))) = (self.path.as_deref(), self.opened.get()) else {
            return Ok(None);
        };
        let seen = std::fs::symlink_metadata(path).and_then(|m| match m.is_file() {
            true => libfreemkv::io::artifact_lock::file_identity(path).map(Some),
            false => Ok(None),
        });
        match seen {
            Ok(id) => Ok((id == Some(*opened)).then_some(path)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
}

impl Sink for OpenedWatch<'_> {
    fn log(&self, level: Level, msg: &str) {
        self.inner.log(level, msg)
    }
    fn title_opened(&self, title: &libfreemkv::DiscTitle) {
        self.inner.title_opened(title)
    }
    fn progress(&self, p: &crate::sink::Progress) {
        self.inner.progress(p)
    }
    fn completed(&self, outcome: &crate::Outcome) {
        self.inner.completed(outcome)
    }
    fn event(&self, e: &Event<'_>) {
        if let Event::OutputOpened { file, .. } = e {
            self.opened.get_or_init(|| *file);
        }
        self.inner.event(e)
    }
    fn should_cancel(&self) -> bool {
        self.inner.should_cancel()
    }
}

// A key refusal before any title started (E7022/E7026/E7034, or a halt), as the loop would
// report it: a refusal is the first planned title's TitleStart, TitleDone(Err) and TitleFailed,
// never read as a Stop; a halt sends no event and is logged cancelled, as between titles.
fn refused_up_front(
    e: libfreemkv::Error,
    plan: &MuxPlan,
    dest: &dyn Fn(usize) -> String,
    sink: &dyn Sink,
) -> RipOutcome {
    let refused = format!("keys refused before any output: {e}");
    let io: io::Error = e.into();
    let first = plan.titles.first().copied().unwrap_or(0);
    let (verdict, code, kind) = (classify_title_error(&io), crate::error_code(&io), io.kind());
    match verdict {
        TitleResult::Halted => sink.log(Level::Info, "cancelled — stopping the whole rip"),
        _ => sink.log(Level::Error, &refused),
    }
    let data = crate::mux::error_data(&io);
    if verdict != TitleResult::Halted && !plan.titles.is_empty() {
        let dest = dest(first);
        sink.event(&Event::TitleStart {
            idx: first,
            dest: &dest,
        });
        let result: io::Result<libfreemkv::MuxOutcome> = Err(io);
        sink.event(&Event::TitleDone {
            idx: first,
            dest: &dest,
            result: result.as_ref(),
        });
        if let Err(error) = &result {
            sink.event(&Event::TitleFailed { idx: first, error });
        }
    }
    match verdict {
        TitleResult::Halted => RipOutcome::Halted,
        TitleResult::DiscLevelNoKey => RipOutcome::NoKey,
        _ => RipOutcome::Failed {
            title_index: first,
            code,
            kind,
            data,
        },
    }
}

// Title `idx` of `opened` through `keys`: an ISO title straight from the image (no rescan),
// a `dir://` folder by its URL with the same set: libfreemkv takes no scanned folder, so
// each title scans it again.
fn mux_opened_title(
    opened: &OpenedImage,
    keys: &KeyRing,
    idx: usize,
    selection: libfreemkv::StreamSelection,
    dest: &str,
    mux: &libfreemkv::MuxOptions,
    sink: &dyn Sink,
) -> io::Result<libfreemkv::MuxOutcome> {
    let title = opened
        .disc
        .titles
        .get(idx)
        .ok_or(libfreemkv::Error::DiscTitleRange {
            index: idx,
            count: opened.disc.titles.len(),
        })?;
    match &opened.source {
        ImageSource::Iso(path) => {
            let opts = libfreemkv::MuxOptions {
                selection,
                ..mux.clone()
            };
            let scanned = libfreemkv::ScannedTitle::of(&opened.disc, idx).ok_or(
                libfreemkv::Error::DiscTitleRange {
                    index: idx,
                    count: opened.disc.titles.len(),
                },
            )?;
            mux_iso_title(path, scanned, keys, dest, &opts, sink)
        }
        ImageSource::Dir(_) => {
            utf8_source(&opened.source)?;
            let input = libfreemkv::InputOptions {
                keys: Some(keys.clone()),
                ..opened.input_options(idx, selection)
            };
            let url = opened.source.url();
            mux_title(&url, dest, input, mux, title.size_bytes, sink)
        }
    }
}

// A `dir://` title muxes through a String URL: a non-UTF-8 folder cannot be named in one.
fn utf8_source(source: &ImageSource) -> io::Result<()> {
    match source {
        ImageSource::Dir(p) if p.to_str().is_none() => {
            Err(libfreemkv::Error::StreamUrlInvalid { url: source.url() }.into())
        }
        _ => Ok(()),
    }
}

// A muxed runtime may differ from the title's by this much (whichever is larger).
const RUNTIME_SLACK_SECS: f64 = 10.0;
const RUNTIME_SLACK_FRACTION: f64 = 0.02;

/// Check an MKV written for `title`: non-empty, at least one track, and a
/// runtime within max(10 s, 2 %) of `title.duration_secs` (skipped when the
/// title declares none). The runtime is the last Cues entry — the writer keeps
/// a title's declared Duration in the header, so only the Cues reflect what was
/// muxed; a file without Cues falls back to the header Duration.
pub fn verify_mkv(path: &Path, title: &libfreemkv::DiscTitle) -> io::Result<libfreemkv::MkvProbe> {
    nonempty_len(path)?;
    let file = io::BufReader::new(std::fs::File::open(path)?);
    check_probe(path, title, libfreemkv::probe_mkv_with_cues(file)?)
}

// The file's length; an empty file fails verify.
fn nonempty_len(path: &Path) -> io::Result<u64> {
    match std::fs::metadata(path)?.len() {
        0 => Err(verify_failed(path, RemuxVerifyKind::Empty)),
        len => Ok(len),
    }
}

fn check_probe(
    path: &Path,
    title: &libfreemkv::DiscTitle,
    probe: libfreemkv::MkvProbe,
) -> io::Result<libfreemkv::MkvProbe> {
    if probe.tracks.is_empty() {
        return Err(verify_failed(path, RemuxVerifyKind::NoTracks));
    }
    let expected = title.duration_secs;
    if expected.is_finite() && expected > 0.0 {
        // A non-finite runtime is no usable runtime.
        let Some(runtime) = muxed_runtime(&probe).filter(|r| r.is_finite()) else {
            return Err(verify_failed(path, RemuxVerifyKind::NoRuntime));
        };
        let slack = RUNTIME_SLACK_SECS.max(expected * RUNTIME_SLACK_FRACTION);
        if (runtime - expected).abs() > slack {
            let kind = RemuxVerifyKind::RuntimeMismatch {
                have_secs: runtime,
                want_secs: expected,
            };
            return Err(verify_failed(path, kind));
        }
    }
    Ok(probe)
}

fn muxed_runtime(probe: &libfreemkv::MkvProbe) -> Option<f64> {
    probe.last_cue_secs.or(probe.duration_secs)
}

// The runtime a verify found, also when that runtime is why it failed.
fn verified_runtime(verified: &io::Result<libfreemkv::MkvProbe>) -> Option<f64> {
    use libfreemkv::Error::RemuxVerifyFailed;
    match verified {
        Ok(probe) => muxed_runtime(probe),
        Err(e) => match e.get_ref()?.downcast_ref::<libfreemkv::Error>()? {
            RemuxVerifyFailed {
                kind: RemuxVerifyKind::RuntimeMismatch { have_secs, .. },
                ..
            } => Some(*have_secs),
            _ => None,
        },
    }
}

fn verify_failed(path: &Path, kind: RemuxVerifyKind) -> io::Error {
    let path = path.display().to_string();
    libfreemkv::Error::RemuxVerifyFailed { kind, path }.into()
}

/// A remux of one title from an image to an MKV.
#[derive(Clone, Debug)]
pub struct RemuxJob {
    pub iso: ImageSource,
    /// 0-based title; `None` picks the main title as a rip would.
    pub title: Option<usize>,
    pub streams: StreamChoice,
    pub target: PathBuf,
    /// Replace an existing `target`. Without it an existing target is refused
    /// before anything is read.
    pub replace: bool,
    /// Optional language tag to mark as the default output audio track (`FlagDefault=1`).
    /// `None` keeps the disc's default.
    pub default_audio_language: Option<String>,
}

/// What [`remux_iso`] produced.
#[derive(Clone, Debug)]
pub struct RemuxReport {
    pub outcome: libfreemkv::MuxOutcome,
    /// The probe of the file now at the target.
    pub verified: libfreemkv::MkvProbe,
    /// An existing file at the target was replaced.
    pub replaced: bool,
    /// The new file's writing-app stamp (see [`libfreemkv::parse_freemkv_version`]).
    pub writing_app: Option<String>,
}

/// Remux one title of `job.iso` to `job.target`: take `<target>.lock`, mux into
/// `<target>.partial`, fsync, [`verify_mkv`], rename over the target and fsync its folder. On
/// failure or cancel the partial file and the lock are removed and an existing target is left
/// as it was; a filesystem that cannot publish without replacing keeps the verified output
/// beside it ([`RemuxUnpublished`]). The chosen title goes to [`Sink::title_opened`]; phases
/// and the mux are reported as [`Event`]s. If the folder does not answer, the removal goes on
/// in the background after 5 s, and a process exit then leaves them.
pub fn remux_iso(job: &RemuxJob, keys: &KeyParams, sink: &dyn Sink) -> io::Result<RemuxReport> {
    remux_iso_with(job, keys, sink, &Halt::new())
}

/// [`remux_iso`] with an op token: stop design v5 §4.4, "additive `remux_iso_with(job,
/// keys, sink, &Halt)`; either input cancels". A cancel is an `Err` whose
/// [`libfreemkv::error_code`] is `Halted`, with `.partial` removed and the target untouched
/// (for a folder that does not answer, see [`remux_iso`]).
pub fn remux_iso_with(
    job: &RemuxJob,
    keys: &KeyParams,
    sink: &dyn Sink,
    halt: &Halt,
) -> io::Result<RemuxReport> {
    remux_iso_sources(job, key_source_factory(keys), sink, halt)
}

/// Remux to a local partial file, then copy a verified result to a partial beside the target
/// before the atomic replacement. The caller owns the staging location; the engine removes both
/// partial files on every exit but the unsupported publish [`remux_iso`] describes, which keeps
/// the verified one beside the target. A folder that does not answer is also as [`remux_iso`]
/// describes. It holds `<staged_partial>.lock` while it runs, so two remuxes given one path take
/// turns; the caller must not hold that lock. A folder that cannot keep a lock file is only
/// logged: the remux goes on without the lock, and the caller then keeps others off that path.
pub fn remux_iso_staged(
    job: &RemuxJob,
    keys: &KeyParams,
    sink: &dyn Sink,
    staged_partial: &Path,
) -> io::Result<RemuxReport> {
    remux_iso_sources_at(
        job,
        key_source_factory(keys),
        sink,
        &Halt::new(),
        Some(staged_partial),
    )
}

// `remux_iso_with` over any key sources: one open, one resolution round for the job's title
// (KU §3.2), then its mux through that set.
pub(crate) fn remux_iso_sources(
    job: &RemuxJob,
    sources: libfreemkv::KeySourceFactory,
    sink: &dyn Sink,
    halt: &Halt,
) -> io::Result<RemuxReport> {
    remux_iso_sources_at(job, sources, sink, halt, None)
}

fn remux_iso_sources_at(
    job: &RemuxJob,
    sources: libfreemkv::KeySourceFactory,
    sink: &dyn Sink,
    halt: &Halt,
    staged_partial: Option<&Path>,
) -> io::Result<RemuxReport> {
    let opts = OpenImageOptions::resolve(sources);
    remux_opening(job, opts, sink, halt, staged_partial)
}

// The remux of `job` over an image opened with `base` (its keys and, in a test, a disc).
fn remux_opening(
    job: &RemuxJob,
    base: OpenImageOptions,
    sink: &dyn Sink,
    halt: &Halt,
    staged_partial: Option<&Path>,
) -> io::Result<RemuxReport> {
    let _awake = crate::KeepAwake::acquire();
    // §4.2: "cancellation is `EngineHalt::is_cancelled() = op.is_cancelled() || extra ||
    // sink.should_cancel()`".
    let halt = EngineHalt::new(halt, None).with_sink(sink);
    let sink = &HaltSink {
        inner: sink,
        halt: &halt,
    };
    refuse_existing(job)?;
    refuse_own_source(job, staged_partial)?;
    utf8_source(&job.iso)?;
    sink.event(&Event::Phase { name: "open" });
    // The open, its title and its keys all run under one halt (KU §2.3 step 13). The title
    // is picked on the probed disc with the job's audio before any key is asked, so the one
    // resolve covers the title muxed (an audio-preferred cut, not the All-audio main title).
    let open = |h: &Halt| -> io::Result<_> {
        let opts = OpenImageOptions {
            halt: Some(h.clone()),
            ..base
        };
        let probed = probe_image(&job.iso, opts)?;
        let idx = pick_title(probed.disc(), job.title, &job.streams.audio)?;
        crate::plan::refuse_unstaged_opened(&job.iso, &probed, idx, h, sink)?;
        let opened = probed.key_traced(KeyScope::Titles(vec![idx])).0?;
        let keys = opened.keys_for(&[idx], Some(h))?;
        Ok((opened, idx, keys))
    };
    let (opened, idx, keys) = halt.linked(open)?;
    let title = &opened.disc.titles[idx];
    let selection = title_selection(title, &job.streams, sink)?;
    crate::plan::warn_default_language(
        job.default_audio_language.as_deref(),
        title,
        &selection,
        sink,
    );
    let mut options = mux_options(false);
    options.default_audio_language =
        crate::streams::canonical_or_raw(job.default_audio_language.as_deref());
    land_verified(
        job,
        idx,
        title,
        sink,
        &halt,
        &OsRemuxIo,
        staged_partial,
        |dest| {
            with_mux_beat(dest, sink, &halt, &OsRemuxIo, |sink| {
                mux_opened_title(&opened, &keys, idx, selection, dest, &options, sink)
            })
        },
    )
}

// `mux`, given the sink the mux of `dest` reports to.
fn with_mux_beat<R>(
    dest: &str,
    sink: &dyn Sink,
    halt: &EngineHalt<'_>,
    rio: &dyn RemuxIo,
    mux: impl FnOnce(&dyn Sink) -> R,
) -> R {
    let beat = MuxBeat {
        inner: sink,
        path: output_file(dest),
        every: rio.timing().lock_beat,
        touch: rio.toucher(),
        beat: Default::default(),
    };
    let r = mux(&beat);
    if let Some(b) = beat.beat.into_inner().unwrap_or_else(|e| e.into_inner()) {
        b.stop(halt);
    }
    r
}

// The mux's sink, whose `"sync"` progress also beats the file the mux writes.
struct MuxBeat<'a> {
    inner: &'a dyn Sink,
    path: Option<PathBuf>,
    every: Duration,
    touch: fn(&std::fs::File),
    beat: std::sync::Mutex<Option<LockBeat>>,
}

impl Sink for MuxBeat<'_> {
    fn log(&self, level: Level, msg: &str) {
        self.inner.log(level, msg)
    }
    fn title_opened(&self, title: &libfreemkv::DiscTitle) {
        self.inner.title_opened(title)
    }
    fn progress(&self, p: &crate::sink::Progress) {
        self.inner.progress(p);
        // The mux's last flush changes neither size nor mtime: its progress beats the file
        // for a lock waiter (T10).
        if p.pass == "sync"
            && let Some(path) = &self.path
        {
            let mut beat = self.beat.lock().unwrap_or_else(|e| e.into_inner());
            beat.get_or_insert_with(|| LockBeat::at(path.clone(), self.every, self.touch))
                .progressed();
        }
    }
    fn completed(&self, outcome: &crate::Outcome) {
        self.inner.completed(outcome)
    }
    fn event(&self, e: &Event<'_>) {
        self.inner.event(e)
    }
    fn should_cancel(&self) -> bool {
        self.inner.should_cancel()
    }
}

// The job's stream choice as PIDs for `title`; an unknown language tag is E9083.
fn title_selection(
    title: &libfreemkv::DiscTitle,
    streams: &StreamChoice,
    sink: &dyn Sink,
) -> io::Result<libfreemkv::StreamSelection> {
    if streams.is_all() {
        return Ok(libfreemkv::StreamSelection::default());
    }
    streams
        .resolve_or_keep(title, sink)
        .map_err(|e| io::Error::from(libfreemkv::Error::from(e)))
}

// Only NotFound means absent: EIO/ESTALE/permission errors surface, so a flaky
// mount never reads as an empty folder.
fn target_present(path: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn refuse_existing(job: &RemuxJob) -> io::Result<()> {
    if !job.replace && target_present(&job.target)? {
        return Err(target_exists(&job.target));
    }
    Ok(())
}

// Whether `p` is the file at `other` under any name. A symlink is not: removing it leaves the
// file it points to.
fn aliases(p: &Path, other: &Path) -> bool {
    let link = std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink());
    !link && file_id(p).is_some_and(|id| file_id(other) == Some(id))
}

// E9079 when the landing would remove or replace what it reads. Replacing a symlink leaves
// the file it points to, so only an image's own path or a plain alias of it counts.
fn refuse_own_source(job: &RemuxJob, staged: Option<&Path>) -> io::Result<()> {
    let partial = partial_path(&job.target);
    let landing = [Some(job.target.as_path()), Some(partial.as_path()), staged];
    let writes = |p: &Path| match &job.iso {
        ImageSource::Iso(iso) => p == iso || aliases(p, iso),
        ImageSource::Dir(root) => crate::plan::writes_over(root, p),
    };
    if landing.into_iter().flatten().any(writes) {
        return Err(libfreemkv::Error::RemuxStagingInvalid.into());
    }
    Ok(())
}

// What a failed no-replace publication may have left at `target`, from libfreemkv's fault
// (`coded_io` wraps the I/O error that carries it).
fn warn_of_publish_fault(e: &io::Error, target: &Path, sink: &dyn Sink) {
    use libfreemkv::io::publish::Fault;
    let inner = e
        .get_ref()
        .and_then(|p| p.downcast_ref::<libfreemkv::Error>());
    let fault = match inner {
        Some(libfreemkv::Error::IoError { source, .. }) => Fault::of(source),
        _ => Fault::of(e),
    };
    let what = match fault {
        Some(Fault::ClaimLeft) => "an empty file may be left there; remove it before a retry",
        Some(Fault::SizeMismatch) => {
            "the remux may already be there, unchecked; look before a retry"
        }
        _ => return,
    };
    let line = format!("could not publish {}: {what}", target.display());
    sink.log(Level::Warn, &crate::mux::log_safe(&line));
}

// Publish atomically without overwriting unless replacement was requested. A failure is a
// coded I/O error (E5000) of its own kind, but a target found there, which is E9084.
fn land(landing: &Path, job: &RemuxJob, rio: &dyn RemuxIo) -> io::Result<()> {
    let published = match job.replace {
        true => rio.replace(landing, &job.target),
        false => rio.publish(landing, &job.target),
    };
    published.map_err(|e| match e.kind() {
        io::ErrorKind::AlreadyExists if !job.replace => target_exists(&job.target),
        _ => coded_io(e),
    })
}

// An OS error as a typed `Error::IoError` payload (so it has a code), keeping its kind.
fn coded_io(e: io::Error) -> io::Error {
    match libfreemkv::error_code(&e) {
        Some(_) => e,
        None => io::Error::new(e.kind(), libfreemkv::Error::from(e)),
    }
}

/// The error of a remux whose target filesystem can neither rename without replacing nor
/// hard-link: the verified output is kept at `kept` for a manual publish, under the first name
/// it can take of `<target>.verified`, `<target>.verified.<n>`, then (all of those taken or not
/// creatable, e.g. too long) `freemkv-remux-<n>.verified` beside the target. Each name is first
/// created empty and exclusively, then the output renamed over it: a file already there is never
/// replaced and two remuxes never keep to one name, but a writer that replaces that placeholder
/// before the rename loses its file. Its code and text are the I/O error's (E5000), shown once
/// (it has no `source`); its kind is `Unsupported`.
#[derive(Debug)]
pub struct RemuxUnpublished {
    pub kept: PathBuf,
    error: io::Error,
}

impl RemuxUnpublished {
    /// The kept output named by a remux error, if it is this one.
    pub fn of(e: &io::Error) -> Option<&Self> {
        e.get_ref()?.downcast_ref()
    }
}

impl std::fmt::Display for RemuxUnpublished {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

impl std::error::Error for RemuxUnpublished {}

// How many numbered names an unpublished output tries, of each form.
const KEPT_NAMES: usize = 16;

// Where an unpublished verified output may be kept, in order: beside the target, never the
// `.partial` a retry sweeps, and not an `.mkv` a library lists.
fn kept_names(target: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    let verified = verified_path(target);
    let numbered = (1..KEPT_NAMES).map(move |n| {
        let mut name = verified.file_name().unwrap_or_default().to_os_string();
        name.push(format!(".{n}"));
        verified.with_file_name(name)
    });
    let short =
        (1..=KEPT_NAMES).map(|n| target.with_file_name(format!("freemkv-remux-{n}.verified")));
    std::iter::once(verified_path(target))
        .chain(numbered)
        .chain(short)
}

fn verified_path(target: &Path) -> PathBuf {
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(".verified");
    target.with_file_name(name)
}

// Move the verified `landing` to the first kept name this remux can reserve (see `keep_at`).
// `None`: no name was taken.
fn keep_unpublished(
    landing: &Path,
    target: &Path,
    sink: &dyn Sink,
    rio: &dyn RemuxIo,
) -> Option<PathBuf> {
    let kept = kept_names(target).find(|name| keep_at(landing, name, rio));
    let msg = match &kept {
        Some(kept) => {
            let shown = crate::mux::log_safe(&kept.display().to_string());
            format!("publish unsupported; verified remux kept at {shown}")
        }
        None => "publish unsupported, and no name beside the target could keep the verified remux"
            .into(),
    };
    sink.log(Level::Warn, &msg);
    kept
}

// Reserve `name` by creating it empty and exclusively (O_EXCL, which a share without no-replace
// rename still honours), then rename `landing` over that placeholder. A failed rename removes the
// placeholder only while it is still the empty file this call created.
fn keep_at(landing: &Path, name: &Path, rio: &dyn RemuxIo) -> bool {
    let reserved = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(name);
    let Ok(placeholder) = reserved else {
        return false;
    };
    let ours = rio.file_id(name);
    drop(placeholder);
    if rio.keep(landing, name).is_ok() {
        return true;
    }
    let empty_file = |m: std::fs::Metadata| m.is_file() && m.len() == 0;
    if ours.is_some()
        && std::fs::symlink_metadata(name).is_ok_and(empty_file)
        && rio.file_id(name) == ours
    {
        let _ = std::fs::remove_file(name);
    }
    false
}

// The identity of the file at `path`: device and inode, or volume serial and file index.
fn file_id(path: &Path) -> Option<(u64, u64)> {
    libfreemkv::io::artifact_lock::file_identity(path).ok()
}

fn target_exists(target: &Path) -> io::Error {
    let path = target.display().to_string();
    libfreemkv::Error::RemuxTargetExists { path }.into()
}

// The requested title, or the main title by the same rule a rip's default uses.
fn pick_title(
    disc: &libfreemkv::Disc,
    title: Option<usize>,
    audio: &StreamFilter,
) -> io::Result<usize> {
    if disc.titles.is_empty() {
        // As a title run and libfreemkv's mux report a source with no titles.
        return Err(libfreemkv::Error::NoStreams.into());
    }
    let picked = match title {
        Some(index) => (index < disc.titles.len()).then_some(index),
        None => crate::SelectionModel::from_titles(&disc.titles).main_title(audio, None),
    };
    picked.ok_or_else(|| {
        libfreemkv::Error::DiscTitleRange {
            index: title.unwrap_or(0),
            count: disc.titles.len(),
        }
        .into()
    })
}

fn partial_path(target: &Path) -> PathBuf {
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(".partial");
    target.with_file_name(name)
}

fn remove_stale_partial(path: &Path) -> io::Result<()> {
    gone(std::fs::remove_file(path))
}

// A removal's result: a file that was not there is removed.
fn gone(removed: io::Result<()>) -> io::Result<()> {
    match removed {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
}

// A call on the target's share, on a worker of its own: a slow share is waited for as long as
// it takes, and a Stop ends the wait, leaving the worker behind.
fn on_share<T: Send + 'static>(
    halt: &EngineHalt<'_>,
    call: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    use std::sync::mpsc::RecvTimeoutError::{Disconnected, Timeout};
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("freemkv-remux-share".into())
        .stack_size(crate::run::SMALL_STACK)
        .spawn(move || {
            let _ = tx.send(call());
        })?;
    loop {
        match rx.recv_timeout(WAIT_SLICE) {
            Ok(result) => return result,
            Err(Disconnected) => {
                return Err(libfreemkv::Error::WorkerLost { op: "share" }.into());
            }
            Err(Timeout) if halt.is_cancelled() => return Err(libfreemkv::Error::Halted.into()),
            Err(Timeout) => {}
        }
    }
}

// Every exit of a landing, a panic included: the files not published are removed, then the
// locks are deleted while held (§4.2). On a worker, so a hung mount costs the caller `wait`
// at most; a lock stays held until the removals it covers end.
struct Cleanup {
    partials: Vec<PathBuf>,
    locks: Vec<ArtifactLock>,
    remove: fn(&Path) -> io::Result<()>,
    wait: Duration,
    // A removal a Stop left running, and its file: waited for before that file's own removal.
    busy: Option<Busy>,
}

// A file, and a channel that closes once its removal has ended.
type Busy = (PathBuf, std::sync::mpsc::Receiver<()>);

impl Cleanup {
    fn disarm(&mut self, published: &Path) {
        self.partials.retain(|p| p != published);
    }
}

// What the cleanup worker takes: the files to remove, the locks to delete after them, and a
// removal still running.
type Work = (Vec<PathBuf>, Vec<ArtifactLock>, Option<Busy>);

fn delete_lock(lock: ArtifactLock) {
    if let Err(e) = lock.delete() {
        tracing::warn!(target: "freemkv::engine", "could not delete the artifact lock: {e}");
    }
}

fn clean((partials, mut locks, mut busy): Work, remove: fn(&Path) -> io::Result<()>) {
    for p in partials {
        if let Some((_, ended)) = busy.take_if(|(path, _)| *path == p) {
            let _ = ended.recv();
        }
        match remove(&p) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => tracing::warn!(
                target: "freemkv::engine",
                path = %p.display(),
                "could not remove a partial file: {e}"
            ),
            _ => {}
        }
        // The stage's lock goes with the stage: removing the next file may hang on its share.
        let own = libfreemkv::io::artifact_lock::lock_path(&p);
        if let Some(i) = locks.iter().position(|l| l.path() == own) {
            delete_lock(locks.remove(i));
        }
    }
    locks.into_iter().for_each(delete_lock);
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        let work = (
            std::mem::take(&mut self.partials),
            std::mem::take(&mut self.locks),
            self.busy.take(),
        );
        let (slot, remove) = (Arc::new(std::sync::Mutex::new(Some(work))), self.remove);
        // Captures only a fn pointer, so it is `Copy`: run here if no thread starts.
        let run = move |slot: &std::sync::Mutex<Option<Work>>| {
            let work = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(work) = work {
                clean(work, remove);
            }
        };
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let theirs = slot.clone();
        let spawned = std::thread::Builder::new()
            .name("freemkv-remux-cleanup".into())
            .stack_size(crate::run::SMALL_STACK)
            .spawn(move || {
                run(&theirs);
                drop(tx);
            });
        if spawned.is_err() {
            return run(&slot);
        }
        if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(self.wait) {
            tracing::warn!(
                target: "freemkv::engine",
                "the remux cleanup is still waiting on its folder"
            );
        }
    }
}

/// The remux path's waits, production values by default; a parameter so tests scale time.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RemuxTiming {
    /// T30: §3.1 "60 s with no bytes read (HR1)".
    pub(crate) verify_stall: Duration,
    /// The staged copy's bound, as T30: 60 s with no bytes written (HR1).
    pub(crate) copy_stall: Duration,
    /// §4.4: "rate-limited to one call per 250 ms".
    pub(crate) activity_every: Duration,
    /// How often real sync/verify progress refreshes the file's mtime for a lock waiter (T10).
    pub(crate) lock_beat: Duration,
    /// How long a return waits for the cleanup, which goes on without it.
    pub(crate) cleanup_wait: Duration,
}

impl Default for RemuxTiming {
    fn default() -> Self {
        Self {
            verify_stall: Duration::from_secs(60),
            copy_stall: Duration::from_secs(60),
            activity_every: Duration::from_millis(250),
            lock_beat: libfreemkv::io::artifact_lock::ARTIFACT_LOCK_WINDOW / 10,
            cleanup_wait: Duration::from_secs(5),
        }
    }
}

/// A reader verify can hand to its worker thread.
pub(crate) trait ReadSeek: Read + Seek + Send {}
impl<T: Read + Seek + Send> ReadSeek for T {}

/// The file primitives of the remux path; a seam so a test can slow or stall them.
pub(crate) trait RemuxIo: Sync {
    /// Make `file` durable: stall-based, `halt`-aware, reporting `(bytes_done, total)`.
    fn sync(
        &self,
        file: &std::fs::File,
        halt: &Halt,
        on_progress: &mut dyn FnMut(u64, u64),
    ) -> io::Result<()>;
    /// Open `path` for the verify reads.
    fn open_read(&self, path: &Path) -> io::Result<Box<dyn ReadSeek>>;
    /// Create `path` for the staged copy; an existing file is refused, never truncated.
    fn create_new(&self, path: &Path) -> io::Result<Box<dyn Write + Send>>;
    /// [`RemuxIo::create_new`] as a plain file, which the copy can hand to the kernel
    /// (`copy_file_range`); `None` (the default) copies through `create_new`'s writer.
    fn create_new_file(&self, _path: &Path) -> io::Result<Option<std::fs::File>> {
        Ok(None)
    }
    fn timing(&self) -> RemuxTiming;
    /// How the landing's cleanup removes a file; a test seam for a mount that hangs.
    fn remover(&self) -> fn(&Path) -> io::Result<()> {
        |path| std::fs::remove_file(path)
    }
    /// How the durable sync opens the file; a test seam for a share that hangs. Read-write:
    /// Windows' FlushFileBuffers needs a handle with GENERIC_WRITE.
    fn opener(&self) -> fn(&Path) -> io::Result<std::fs::File> {
        |path| {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
        }
    }
    /// How a beat bumps the mtime of the file it works on; a test seam for a share that hangs.
    fn toucher(&self) -> fn(&std::fs::File) {
        |file| {
            let _ = file.set_modified(std::time::SystemTime::now());
        }
    }
    /// Move `landing` to `target` only if `target` is absent.
    fn publish(&self, landing: &Path, target: &Path) -> io::Result<()> {
        libfreemkv::io::publish::no_replace(landing, target)
    }
    /// Move `landing` to `target`, replacing it.
    fn replace(&self, landing: &Path, target: &Path) -> io::Result<()> {
        std::fs::rename(landing, target)
    }
    /// The identity of the file at `path`; a test seam for an unreadable identity.
    fn file_id(&self, path: &Path) -> Option<(u64, u64)> {
        file_id(path)
    }
    /// Move an unpublished `landing` over the placeholder this remux reserved at `name`.
    fn keep(&self, landing: &Path, name: &Path) -> io::Result<()> {
        std::fs::rename(landing, name)
    }
}

/// The production primitives: libfreemkv's durable sync and plain file reads.
pub(crate) struct OsRemuxIo;

impl RemuxIo for OsRemuxIo {
    // T12b (§3.1): "routes both through `io::durable_sync_file` (§4.5): halt- and
    // `should_cancel`-aware, stall-based, and reporting Sink `"sync"` progress".
    fn sync(
        &self,
        file: &std::fs::File,
        halt: &Halt,
        on_progress: &mut dyn FnMut(u64, u64),
    ) -> io::Result<()> {
        libfreemkv::io::durable_sync_file(file, Some(halt), on_progress)
    }

    fn open_read(&self, path: &Path) -> io::Result<Box<dyn ReadSeek>> {
        Ok(Box::new(std::fs::File::open(path)?))
    }

    fn create_new(&self, path: &Path) -> io::Result<Box<dyn Write + Send>> {
        Ok(Box::new(create_new_file(path)?))
    }

    fn create_new_file(&self, path: &Path) -> io::Result<Option<std::fs::File>> {
        create_new_file(path).map(Some)
    }

    fn timing(&self) -> RemuxTiming {
        RemuxTiming::default()
    }
}

// `path` created for writing; an existing file is refused, never truncated.
fn create_new_file(path: &Path) -> io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

// A staged remux writes elsewhere, and a waiter on `<target>.lock` watches `<target>.partial`:
// that file stands in from the start, its mtime following the stage's. Detached: the share
// may hang.
struct Beacon {
    stop: std::sync::mpsc::Sender<()>,
    ended: std::sync::mpsc::Receiver<()>,
}

impl Beacon {
    fn start(stage: &Path, beacon: &Path, every: Duration) -> Option<Self> {
        remove_stale_partial(beacon)
            .and_then(|()| create_new_file(beacon).map(drop))
            .inspect_err(|e| {
                tracing::warn!(
                    target: "freemkv::engine",
                    "no progress file for a waiting remux: {e}"
                );
            })
            .ok()?;
        Self::follow(stage, beacon, every)
    }

    // The mtime of `to` follows every change of `from`.
    fn follow(from: &Path, to: &Path, every: Duration) -> Option<Self> {
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let (over, ended) = std::sync::mpsc::channel::<()>();
        let (from, to) = (from.to_path_buf(), to.to_path_buf());
        let follow = move || {
            use std::sync::mpsc::RecvTimeoutError::Timeout;
            let _over = over;
            let mut seen = None;
            while let Err(Timeout) = stopped.recv_timeout(every) {
                let stat = std::fs::metadata(&from).ok();
                let now = stat.map(|m| (m.len(), m.modified().ok()));
                if now.is_some() && now != seen {
                    seen = now;
                    let file = std::fs::OpenOptions::new().write(true).open(&to);
                    let _ = file.and_then(|f| f.set_modified(std::time::SystemTime::now()));
                }
            }
        };
        std::thread::Builder::new()
            .name("freemkv-remux-beacon".into())
            .stack_size(crate::run::SMALL_STACK)
            .spawn(follow)
            .ok()?;
        Some(Beacon { stop, ended })
    }

    // Ends it before the copy takes its file over; a hung beat is left behind.
    fn stop(self) {
        drop(self.stop);
        let _ = self.ended.recv_timeout(Duration::from_secs(2));
    }
}

// Says what a completed mux did not carry over, before it lands on a file that may be whole.
fn warn_of_loss(outcome: &libfreemkv::MuxOutcome, target: &Path, replaced: bool, sink: &dyn Sink) {
    let streams = &outcome.undelivered_streams;
    if outcome.lost_bytes == 0 && outcome.errors == 0 && streams.is_empty() {
        return;
    }
    let line = format!(
        "the remux is not whole ({} bytes lost, {} errors, streams not written: {streams:?}); \
         {} {}",
        outcome.lost_bytes,
        outcome.errors,
        if replaced {
            "it replaces"
        } else {
            "it lands at"
        },
        target.display()
    );
    sink.log(Level::Warn, &crate::mux::log_safe(&line));
}

// Mux (via `mux`, given the partial file's sink URL), verify, and move into place.
#[allow(clippy::too_many_arguments)]
fn land_verified(
    job: &RemuxJob,
    idx: usize,
    title: &libfreemkv::DiscTitle,
    sink: &dyn Sink,
    halt: &EngineHalt<'_>,
    rio: &dyn RemuxIo,
    staged_partial: Option<&Path>,
    mux: impl FnOnce(&str) -> io::Result<libfreemkv::MuxOutcome>,
) -> io::Result<RemuxReport> {
    let timing = rio.timing();
    sink.title_opened(title);
    let target_partial = partial_path(&job.target);
    let partial = staged_partial.unwrap_or(&target_partial);
    if partial == job.target || (staged_partial.is_some() && partial == target_partial) {
        return Err(libfreemkv::Error::RemuxStagingInvalid.into());
    }
    // The mux takes a String URL: a non-UTF-8 path would be written under a lossy name.
    let Some(partial_str) = partial.to_str() else {
        let url = format!("mkv://{}", partial.display());
        return Err(libfreemkv::Error::StreamUrlInvalid { url }.into());
    };
    // §4.2: "`land_verified` … takes `<target>.lock` (the §2.5 acquire loop) **before**
    // creating `.partial`"; "deleted while held on every exit" (dropped last).
    // A waiter watches `<target>.partial`: this remux's own output, or a staged one's beacon.
    let lock = halt.linked(|h| ArtifactLock::acquire(&job.target, &[], h))?;
    let mut cleanup = Cleanup {
        partials: Vec::new(),
        locks: vec![lock],
        remove: rio.remover(),
        wait: timing.cleanup_wait,
        busy: None,
    };
    // Checked again: the target may have appeared while this remux waited for the lock.
    refuse_existing(job)?;
    // `<target>.lock` exists and is held, so it shows a stage that names the target another way
    // (a linked folder, a second mount, letter case), with or without a file there yet.
    use libfreemkv::io::artifact_lock::lock_path;
    if staged_partial.is_some()
        && (aliases(partial, &job.target) || aliases(&lock_path(partial), &lock_path(&job.target)))
    {
        return Err(libfreemkv::Error::RemuxStagingInvalid.into());
    }
    let mut beacon = None;
    if staged_partial.is_some() {
        // The stage is `<target>.partial` under another name, and a remux is at work in it: the
        // beacon would remove its file.
        if aliases(&lock_path(partial), &lock_path(&target_partial)) {
            return Err(libfreemkv::Error::RemuxStagingInvalid.into());
        }
        cleanup.partials.push(target_partial.clone());
        // Before the wait below: a remux queued on the target must see this one alive.
        beacon = Beacon::start(partial, &target_partial, timing.lock_beat);
        // The same name again, with nobody in it: the stage is the beacon itself.
        if aliases(partial, &target_partial) {
            return Err(libfreemkv::Error::RemuxStagingInvalid.into());
        }
        // Two remuxes may be given one stage: its own lock keeps the second off it until the
        // first is done.
        match halt.linked(|h| ArtifactLock::acquire(partial, &[partial], h)) {
            Ok(l) => cleanup.locks.push(l),
            Err(e @ (libfreemkv::Error::Halted | libfreemkv::Error::TimedOut { .. })) => {
                return Err(e.into());
            }
            Err(e) => tracing::warn!(target: "freemkv::engine", "no lock on the staged file: {e}"),
        }
    }
    remove_stale_partial(partial)?;
    // First, so the stage and its lock go before the share is asked (`clean`).
    cleanup.partials.insert(0, partial.to_path_buf());

    sink.event(&Event::Phase { name: "mux" });
    let dest = format!("mkv://{partial_str}");
    sink.event(&Event::TitleStart { idx, dest: &dest });
    // The title's verdict, as `mux_image_titles_with` reports it: incomplete is an Err.
    let result = mux(&dest).and_then(|outcome| finished(outcome, idx, halt));
    sink.event(&Event::TitleDone {
        idx,
        dest: &dest,
        result: result.as_ref(),
    });
    let outcome = result?;
    durable_sync(rio, partial, halt, sink, timing)?;

    // Each verify (the local file, then a staged NAS copy) is its own phase and verdict.
    let verify = |path: &Path| {
        sink.event(&Event::Phase { name: "verify" });
        let verified = verify_watched(path, title, halt, sink, rio, timing);
        if !verified.as_ref().is_err_and(libfreemkv::is_halt) {
            sink.event(&Event::Verify {
                path,
                ok: verified.is_ok(),
                runtime_secs: verified_runtime(&verified),
                expected_secs: title.duration_secs,
            });
        }
        verified
    };
    let verified = verify(partial)?;

    if staged_partial.is_some() {
        sink.event(&Event::Phase { name: "copy" });
        if let Some(b) = beacon.take() {
            b.stop();
        }
        let (running, ended) = std::sync::mpsc::channel::<()>();
        cleanup.busy = Some((target_partial.clone(), ended));
        let (remove, stale) = (rio.remover(), target_partial.clone());
        on_share(halt, move || {
            let _running = running;
            gone(remove(&stale))
        })?;
        // Another remux may wait on the stage's lock: the stage's mtime follows the copy.
        let relay = Beacon::follow(&target_partial, partial, timing.lock_beat);
        copy_staged(partial, &target_partial, halt, sink, rio, timing)?;
        // Check the NAS copy itself before replacing an existing library file.
        verify(&target_partial)?;
        if let Some(r) = relay {
            r.stop();
        }
    }

    sink.event(&Event::Phase { name: "replace" });
    // Re-checked: the target may have appeared while the title muxed.
    refuse_existing(job)?;
    let replaced = target_present(&job.target)?;
    let landing = if staged_partial.is_some() {
        &target_partial
    } else {
        partial
    };
    // §2.6: "**Done after Stop** only if the commit … happened before `t_cancel`"; the rename
    // is the commit, so a Stop that arrived before it leaves the target untouched.
    if halt.is_cancelled() {
        return Err(libfreemkv::Error::Halted.into());
    }
    warn_of_loss(&outcome, &job.target, replaced, sink);
    if let Err(e) = land(landing, job, rio) {
        if !job.replace {
            warn_of_publish_fault(&e, &job.target, sink);
        }
        // No publication without replacing: a retry would fail the same way after the whole
        // mux again, so the verified output is kept for a manual publish.
        if !job.replace
            && e.kind() == io::ErrorKind::Unsupported
            && let Some(kept) = keep_unpublished(landing, &job.target, sink, rio)
        {
            cleanup.disarm(landing);
            let kind = e.kind();
            return Err(io::Error::new(kind, RemuxUnpublished { kept, error: e }));
        }
        return Err(e);
    }
    // A publish by hard link can leave the landing behind: still the target's own file, it is
    // ours to remove, and at once. A renamed landing's name is free for another host.
    if aliases(landing, &job.target)
        && let Err(e) = (rio.remover())(landing)
    {
        tracing::warn!(target: "freemkv::engine", "could not remove a partial file: {e}");
    }
    cleanup.disarm(landing);
    // The rename committed: a Stop or a failure during the folder sync cuts only the sync
    // short (§2.6, §4.4), and the caller is still told the target was replaced.
    match sync_parent(rio, &job.target, halt) {
        Err(e) if libfreemkv::is_halt(&e) => sink.log(
            Level::Warn,
            "stopped during the folder sync after the target was replaced; the rename may not be durable yet",
        ),
        Err(e) => sink.log(
            Level::Warn,
            &format!("the target was replaced but its folder sync failed: {e}"),
        ),
        Ok(()) => {}
    }
    if replaced {
        sink.event(&Event::Replaced { path: &job.target });
    }
    Ok(RemuxReport {
        outcome,
        writing_app: verified.writing_app.clone(),
        verified,
        replaced,
    })
}

// The staged copy on a worker, waited on as verify is: Stop within a slice, and
// `TimedOut { op: "copy" }` after `copy_stall` with no bytes written (§3.1 HR1).
fn copy_staged(
    source: &Path,
    destination: &Path,
    halt: &EngineHalt<'_>,
    sink: &dyn Sink,
    rio: &dyn RemuxIo,
    timing: RemuxTiming,
) -> io::Result<()> {
    let mut src = std::fs::File::open(source)?;
    let total = src.metadata()?.len();
    let mut dst = match rio.create_new_file(destination)? {
        Some(file) => StagedDst::File(file),
        None => StagedDst::Writer(rio.create_new(destination)?),
    };
    let copied = Arc::new(AtomicU64::new(0));
    let quit = Arc::new(AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel();
    let (count, stop) = (copied.clone(), quit.clone());
    std::thread::Builder::new()
        .name("freemkv-remux-copy".into())
        .stack_size(crate::run::SMALL_STACK)
        .spawn(move || {
            let result = copy_all(&mut src, &mut dst, &count, &stop);
            // Sent before the close, which may flush for minutes: the sync below waits on that.
            let _ = tx.send(result);
            drop((src, dst));
        })?;
    let speed = std::cell::RefCell::new(file_speed());
    let report = |done: u64| rated(&mut speed.borrow_mut(), "copy", done, total);
    let beat = LockBeat::new(None, timing.lock_beat, rio.toucher());
    let watched = watch_worker(
        &rx,
        &copied,
        "copy",
        timing.copy_stall,
        halt,
        sink,
        timing,
        beat,
        &report,
    );
    // A leaked worker holds both files until its write returns: empty the local stage so its
    // blocks free now (never the NAS side, which may be the hung mount).
    if watched.is_err() {
        quit.store(true, Ordering::Relaxed);
        if let Ok(f) = std::fs::OpenOptions::new().write(true).open(source) {
            let _ = f.set_len(0);
        }
    }
    let done = watched??;
    let want = total;
    if done != want {
        return Err(libfreemkv::Error::StagedCopySizeMismatch { have: done, want }.into());
    }
    durable_sync(rio, destination, halt, sink, timing)?;
    let have = std::fs::metadata(destination)?.len();
    if have != want {
        return Err(libfreemkv::Error::StagedCopySizeMismatch { have, want }.into());
    }
    Ok(())
}

// Where the staged copy writes: a plain file (kernel copy on Linux) or any writer.
enum StagedDst {
    File(std::fs::File),
    Writer(Box<dyn Write + Send>),
}

// Bytes per copy call: progress and `quit` are checked between calls. The stall watchdog sees
// only that progress, so this over `copy_stall` is the slowest copy it lets live (17 KB/s).
const COPY_CHUNK: usize = 1 << 20;

// The copy worker; `copied` is its progress, `quit` set once the caller gave up.
fn copy_all(
    src: &mut std::fs::File,
    dst: &mut StagedDst,
    copied: &AtomicU64,
    quit: &AtomicBool,
) -> io::Result<u64> {
    match dst {
        #[cfg(target_os = "linux")]
        StagedDst::File(file) => copy_kernel(src, file, copied, quit),
        #[cfg(not(target_os = "linux"))]
        StagedDst::File(file) => copy_buffered(src, file, copied, quit),
        StagedDst::Writer(w) => copy_buffered(src, &mut **w, copied, quit),
    }
}

// File to file in the kernel (std's `io::copy` uses `copy_file_range`, falling back to
// sendfile or a buffer itself), no userspace copy; same progress and stop checks per chunk.
#[cfg(target_os = "linux")]
fn copy_kernel(
    src: &mut std::fs::File,
    dst: &mut std::fs::File,
    copied: &AtomicU64,
    quit: &AtomicBool,
) -> io::Result<u64> {
    let mut done = 0u64;
    loop {
        if quit.load(Ordering::Relaxed) {
            return Err(libfreemkv::Error::Halted.into());
        }
        let n = io::copy(&mut Read::take(&mut *src, COPY_CHUNK as u64), &mut *dst)?;
        if n == 0 {
            return Ok(done);
        }
        done += n;
        copied.store(done, Ordering::Relaxed);
    }
}

// The portable loop, through a buffer.
fn copy_buffered(
    src: &mut std::fs::File,
    dst: &mut dyn Write,
    copied: &AtomicU64,
    quit: &AtomicBool,
) -> io::Result<u64> {
    let mut buf = vec![0u8; COPY_CHUNK];
    let mut done = 0u64;
    loop {
        if quit.load(Ordering::Relaxed) {
            return Err(libfreemkv::Error::Halted.into());
        }
        let n = src.read(&mut buf)?;
        if n == 0 {
            break;
        }
        dst.write_all(&buf[..n])?;
        done += n as u64;
        copied.store(done, Ordering::Relaxed);
    }
    dst.flush()?;
    Ok(done)
}

// A `Sink::progress` of `pass` (§4.4 "`Progress.pass` values are stable keys").
fn activity(pass: &'static str, bytes_done: u64, bytes_total: u64) -> crate::sink::Progress {
    crate::sink::Progress {
        pass: std::borrow::Cow::Borrowed(pass),
        bytes_done,
        bytes_total,
        ..Default::default()
    }
}

// The estimator of one `sync`, `verify` or `copy` pass.
fn file_speed() -> crate::SpeedEstimator {
    let mut speed = crate::SpeedEstimator::new();
    speed.set_between_files(true);
    speed
}

// [`activity`] with the speed and time left derived by `speed`.
fn rated(
    speed: &mut crate::SpeedEstimator,
    pass: &'static str,
    done: u64,
    total: u64,
) -> crate::sink::Progress {
    let (speed_bps, eta_secs) = speed.sample(done, total);
    crate::sink::Progress {
        speed_bps,
        eta_secs,
        ..activity(pass, done, total)
    }
}

// §4.4: "on **every** increase of `bytes_done`, rate-limited to one call per 250 ms";
// "No synthetic heartbeats: every call means real forward progress".
struct Activity {
    every: Duration,
    last_at: Option<Instant>,
    last: u64,
}

impl Activity {
    fn new(every: Duration) -> Self {
        Self {
            every,
            last_at: None,
            last: 0,
        }
    }

    // Whether an increase to `done` is reported now; `last` always forces it.
    fn due(&mut self, done: u64, last: bool) -> bool {
        let grew = done > self.last;
        let spaced = self.last_at.is_none_or(|t| t.elapsed() >= self.every);
        if grew && (spaced || last) {
            self.last = done;
            self.last_at = Some(Instant::now());
            return true;
        }
        false
    }
}

// T10 (§2.5): a waiter on `<target>.lock` sees the holder live only while the `.partial` changes
// size or mtime. Sync and verify change neither, so their progress bumps its mtime, at most once
// per `every` and on a thread of its own: a share may write back first, or hang.
struct LockBeat {
    tick: Option<std::sync::mpsc::SyncSender<()>>,
    ended: std::sync::mpsc::Receiver<()>,
    every: Duration,
    last: Option<Instant>,
}

impl LockBeat {
    // No file, or no thread for it: no beats (best effort).
    fn new(file: Option<std::fs::File>, every: Duration, touch: fn(&std::fs::File)) -> Self {
        Self::spawn(file.map(|f| move || Some(f)), every, touch)
    }

    // `new` for a file not yet open: the beat's thread opens it, as a hung share must not
    // block the caller.
    fn at(path: PathBuf, every: Duration, touch: fn(&std::fs::File)) -> Self {
        let open = move || std::fs::OpenOptions::new().write(true).open(path).ok();
        Self::spawn(Some(open), every, touch)
    }

    fn spawn<F>(open: Option<F>, every: Duration, touch: fn(&std::fs::File)) -> Self
    where
        F: FnOnce() -> Option<std::fs::File> + Send + 'static,
    {
        let (tick, ticks) = std::sync::mpsc::sync_channel::<()>(1);
        let (over, ended) = std::sync::mpsc::channel::<()>();
        let started = open.and_then(|open| {
            let beats = move || {
                // Dropped in reverse: `ended` closes only once the file is closed.
                let _over = over;
                let Some(file) = open() else { return };
                while ticks.recv().is_ok() {
                    touch(&file);
                }
            };
            std::thread::Builder::new()
                .name("freemkv-remux-beat".into())
                .stack_size(crate::run::SMALL_STACK)
                .spawn(beats)
                .ok()
        });
        Self {
            tick: started.map(|_| tick),
            ended,
            every,
            last: None,
        }
    }

    // Never blocks: a beat still under way stands for this one.
    fn progressed(&mut self) {
        if self.last.is_some_and(|t| t.elapsed() < self.every) {
            return;
        }
        if let Some(tick) = &self.tick {
            let _ = tick.try_send(());
        }
        self.last = Some(Instant::now());
    }

    // Ends it once its file is closed, so a rename finds no open handle; one that hangs is left
    // behind after 2 s or at a Stop.
    fn stop(self, halt: &EngineHalt<'_>) {
        use std::sync::mpsc::RecvTimeoutError::Timeout;
        drop(self.tick);
        let start = Instant::now();
        while let Err(Timeout) = self.ended.recv_timeout(WAIT_SLICE) {
            if halt.is_cancelled() || start.elapsed() >= Duration::from_secs(2) {
                return;
            }
        }
    }
}

// T12b: the `.partial`'s durable sync, preceded by `Event::Phase { name: "sync" }` (§4.4).
fn durable_sync(
    rio: &dyn RemuxIo,
    partial: &Path,
    halt: &EngineHalt<'_>,
    sink: &dyn Sink,
    timing: RemuxTiming,
) -> io::Result<()> {
    sink.event(&Event::Phase { name: "sync" });
    let (open, path) = (rio.opener(), partial.to_path_buf());
    let file = on_share(halt, move || open(&path))?;
    let mut every = Activity::new(timing.activity_every);
    let mut speed = file_speed();
    let mut beat = LockBeat::new(file.try_clone().ok(), timing.lock_beat, rio.toucher());
    let synced = halt.linked(|h| {
        rio.sync(&file, h, &mut |done, total| {
            beat.progressed();
            if every.due(done, done >= total) {
                sink.progress(&rated(&mut speed, "sync", done, total));
            }
        })
    });
    if synced.is_ok() {
        beat.stop(halt);
    } else {
        // Closing may flush to the mount that just stalled (detached, best effort).
        let _ = std::thread::Builder::new().spawn(move || drop(file));
    }
    synced
}

// Makes the rename durable through the same stall-based, halt-aware sync. Windows cannot
// open a directory for this; NTFS journals it (§4.5 "`sync_parent`, Unix only").
fn sync_parent(rio: &dyn RemuxIo, path: &Path, halt: &EngineHalt<'_>) -> io::Result<()> {
    #[cfg(unix)]
    if let Some(dir) = path.parent() {
        let dir = if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            dir
        };
        let dir = std::fs::File::open(dir)?;
        halt.linked(|h| rio.sync(&dir, h, &mut |_, _| {}))?;
    }
    #[cfg(not(unix))]
    let _ = (rio, path, halt);
    Ok(())
}

// Counts the bytes each read returns; seeks count nothing (§4.5, the counting reader).
struct Counting<R> {
    inner: R,
    read: Arc<AtomicU64>,
}

impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

impl<R: Seek> Seek for Counting<R> {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

// [`verify_mkv`] with its reads on a worker the caller waits on halt-aware: T30 (§4.5),
// "60 s with no bytes read → `TimedOut { op: "verify" }` (E9073)"; a cancel leaks the worker.
fn verify_watched(
    path: &Path,
    title: &libfreemkv::DiscTitle,
    halt: &EngineHalt<'_>,
    sink: &dyn Sink,
    rio: &dyn RemuxIo,
    timing: RemuxTiming,
) -> io::Result<libfreemkv::MkvProbe> {
    let total = nonempty_len(path)?;
    let read = Arc::new(AtomicU64::new(0));
    let reader = Counting {
        inner: io::BufReader::new(rio.open_read(path)?),
        read: read.clone(),
    };
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("freemkv-remux-verify".into())
        .spawn(move || {
            let _ = tx.send(libfreemkv::probe_mkv_with_cues(reader));
        })?;
    let beat_file = std::fs::OpenOptions::new().write(true).open(path).ok();
    let beat = LockBeat::new(beat_file, timing.lock_beat, rio.toucher());
    let speed = std::cell::RefCell::new(file_speed());
    // The probe reads the header and the index only, never `total` bytes: no time left.
    let report = |done: u64| crate::sink::Progress {
        eta_secs: None,
        ..rated(&mut speed.borrow_mut(), "verify", done, total)
    };
    let probe = watch_worker(
        &rx,
        &read,
        "verify",
        timing.verify_stall,
        halt,
        sink,
        timing,
        beat,
        &report,
    )?;
    check_probe(path, title, probe?)
}

// Waits halt-aware on a worker whose forward progress is the byte count `moved`, reported
// through `report` and `beat`: `Halted` on a cancel, `TimedOut { op }` after `stall` with no
// progress. Either return leaks the worker.
#[allow(clippy::too_many_arguments)]
fn watch_worker<T>(
    rx: &std::sync::mpsc::Receiver<T>,
    moved: &AtomicU64,
    op: &'static str,
    stall: Duration,
    halt: &EngineHalt<'_>,
    sink: &dyn Sink,
    timing: RemuxTiming,
    mut beat: LockBeat,
    report: &dyn Fn(u64) -> crate::sink::Progress,
) -> io::Result<T> {
    let progress = libfreemkv::halt::Liveness::new();
    let mut timer = StallTimer::new(stall, &progress);
    let (mut every, mut seen) = (Activity::new(timing.activity_every), 0);
    loop {
        let done = rx.recv_timeout(WAIT_SLICE);
        let now = moved.load(Ordering::Relaxed);
        if now > seen {
            seen = now;
            progress.bump();
            beat.progressed();
        }
        if every.due(now, done.is_ok()) {
            sink.progress(&report(now));
        }
        match done {
            Ok(result) => {
                beat.stop(halt);
                return Ok(result);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err(libfreemkv::Error::WorkerLost { op }.into());
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
        if halt.is_cancelled() {
            return Err(libfreemkv::Error::Halted.into());
        }
        if timer.poll(&progress) == Stall::Expired {
            return Err(libfreemkv::Error::TimedOut { op }.into());
        }
    }
}

#[cfg(test)]
mod stop_tests;

#[cfg(test)]
#[path = "remux_tests.rs"]
mod tests;
