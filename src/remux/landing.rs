//! Landing a remux: the target checks, mux → sync → verify → replace, and what is kept
//! when the target's filesystem cannot publish.

use super::beats::{Activity, Beacon, LockBeat};
use super::cleanup::{Cleanup, on_share};
use super::copy::copy_staged;
use super::mux_titles::finished;
use super::rio::{RemuxIo, RemuxTiming};
use super::verify::{verified_runtime, verify_watched};
use super::{RemuxJob, RemuxReport};
use crate::engine_halt::EngineHalt;
use crate::image::ImageSource;
use crate::sink::{Event, Level, Sink};
use crate::speed::{file_speed, rated};
use libfreemkv::io::ArtifactLock;
use std::io;
use std::path::{Path, PathBuf};

// Only NotFound means absent: EIO/ESTALE/permission errors surface, so a flaky
// mount never reads as an empty folder.
pub(super) fn target_present(path: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

pub(super) fn refuse_existing(job: &RemuxJob) -> io::Result<()> {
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
pub(super) fn refuse_own_source(job: &RemuxJob, staged: Option<&Path>) -> io::Result<()> {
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
pub(super) fn land(landing: &Path, job: &RemuxJob, rio: &dyn RemuxIo) -> io::Result<()> {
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
pub(super) const KEPT_NAMES: usize = 16;

// Where an unpublished verified output may be kept, in order: beside the target, never the
// `.partial` a retry sweeps, and not an `.mkv` a library lists.
pub(super) fn kept_names(target: &Path) -> impl Iterator<Item = PathBuf> + '_ {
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

pub(super) fn verified_path(target: &Path) -> PathBuf {
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(".verified");
    target.with_file_name(name)
}

// Move the verified `landing` to the first kept name this remux can reserve (see `keep_at`).
// `None`: no name was taken.
pub(super) fn keep_unpublished(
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
pub(super) fn file_id(path: &Path) -> Option<(u64, u64)> {
    libfreemkv::io::artifact_lock::file_identity(path).ok()
}

pub(super) fn target_exists(target: &Path) -> io::Error {
    let path = target.display().to_string();
    libfreemkv::Error::RemuxTargetExists { path }.into()
}

pub(super) fn partial_path(target: &Path) -> PathBuf {
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(".partial");
    target.with_file_name(name)
}

pub(super) fn remove_stale_partial(path: &Path) -> io::Result<()> {
    gone(std::fs::remove_file(path))
}

// A removal's result: a file that was not there is removed.
fn gone(removed: io::Result<()>) -> io::Result<()> {
    match removed {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        removed => removed,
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
pub(super) fn land_verified(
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

// T12b: the `.partial`'s durable sync, preceded by `Event::Phase { name: "sync" }` (§4.4).
pub(super) fn durable_sync(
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
