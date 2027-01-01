//! The title loop over an opened image: which titles to mux (`MuxPlan`), each title's mux,
//! and the file a failed title leaves behind.

use super::mux_options;
use crate::engine_halt::EngineHalt;
use crate::image::{ImageSource, OpenedImage};
use crate::mux::{
    RipOutcome, TitleResult, classify_title_error, mux_iso_title, mux_title, run_titles,
};
use crate::sink::{Event, Level, Sink};
use libfreemkv::keys::KeyRing;
use std::io;
use std::path::{Path, PathBuf};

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

    pub(super) fn selection_for(&self, idx: usize) -> libfreemkv::StreamSelection {
        self.streams
            .iter()
            .find(|(i, _)| *i == idx)
            .map(|(_, s)| s.clone())
            .unwrap_or_default()
    }
}

// The title loop of `mux_image_titles_with`, each title muxed by `mux` into the sink it is
// given (the title's watch, which notes the output opening).
pub(super) fn mux_titles(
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
pub(super) fn finished(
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
pub(super) struct OpenedWatch<'a> {
    inner: &'a dyn Sink,
    path: Option<PathBuf>,
    pub(super) opened: std::sync::OnceLock<Option<(u64, u64)>>,
}

impl<'a> OpenedWatch<'a> {
    pub(super) fn new(inner: &'a dyn Sink, dest: &str) -> Self {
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
pub(super) fn refused_up_front(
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
pub(super) fn mux_opened_title(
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
pub(super) fn utf8_source(source: &ImageSource) -> io::Result<()> {
    match source {
        ImageSource::Dir(p) if p.to_str().is_none() => {
            Err(libfreemkv::Error::StreamUrlInvalid { url: source.url() }.into())
        }
        _ => Ok(()),
    }
}
