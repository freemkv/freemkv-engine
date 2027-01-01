//! Muxing titles out of an opened image, verifying the MKV that comes out, and
//! the verified in-place remux a library runs when the engine improves.
//!
//! Stop (design v5 §4.2, §4.4): `Sink::should_cancel` stays a first-class cancel input,
//! and the additive `_with` entries add an op token; either cancels every wait here (the
//! mux, the `<target>.lock` wait, the durable sync and verify). Sync and verify report
//! real progress as `Sink::progress` passes `"sync"` / `"verify"` (§4.5, T12b, T30).

mod beats;
mod cleanup;
mod copy;
mod landing;
mod mux_titles;
mod rio;
mod verify;

pub use landing::RemuxUnpublished;
pub use mux_titles::MuxPlan;
pub(crate) use mux_titles::output_file;
pub use verify::verify_mkv;

use beats::with_mux_beat;
use landing::{land_verified, refuse_existing, refuse_own_source};
use mux_titles::{mux_opened_title, mux_titles, refused_up_front, utf8_source};
use rio::OsRemuxIo;

use crate::engine_halt::EngineHalt;
use crate::image::{ImageSource, OpenImageOptions, OpenedImage, probe_image};
use crate::job::{StreamChoice, StreamFilter};
use crate::keys::{KeyParams, key_source_factory};
use crate::mux::RipOutcome;
#[cfg(doc)]
use crate::mux::run_titles;
use crate::sink::{Event, Sink, Tap};
use libfreemkv::Halt;
use libfreemkv::keys::KeyScope;
use std::io;
use std::path::{Path, PathBuf};

// Names the test modules take from `super::*`.
#[cfg(test)]
use beats::{Activity, LockBeat};
#[cfg(test)]
use cleanup::Cleanup;
#[cfg(test)]
use copy::{StagedDst, copy_all, copy_staged};
#[cfg(all(test, unix))]
use landing::target_present;
#[cfg(test)]
use landing::{
    KEPT_NAMES, durable_sync, file_id, keep_unpublished, kept_names, land, partial_path,
    remove_stale_partial, target_exists, verified_path,
};
#[cfg(test)]
use mux_titles::OpenedWatch;
#[cfg(test)]
use rio::{ReadSeek, RemuxIo, RemuxTiming, create_new_file};
#[cfg(test)]
use verify::{check_probe, watch_worker};

#[cfg(test)]
use crate::sink::Level;
#[cfg(test)]
use crate::speed::{activity, file_speed, rated};
#[cfg(test)]
use libfreemkv::halt::{Stall, StallTimer};
#[cfg(test)]
use libfreemkv::io::ArtifactLock;
#[cfg(test)]
use std::io::{Read, Seek, Write};
#[cfg(test)]
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(test)]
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
    let sink = &Tap {
        halt: Some(&halt),
        ..Tap::over(sink)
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
    let sink = &Tap {
        halt: Some(&halt),
        ..Tap::over(sink)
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

#[cfg(test)]
mod stop_tests;

#[cfg(test)]
#[path = "remux_tests.rs"]
mod tests;
