//! AACS key-source orchestration and the rip's up-front key set, shared by every front-end.
//!
//! Both the CLI and the desktop UI build the SAME local-first ordered
//! [`freemkv_keysources::KeySource`] list ([`key_source_factory`]) and resolve a rip's keys
//! through one acquisition ([`resolve_for_rip`] and its `_traced` and `_observed` forms, or
//! `open_image` for an image) before any output (keys-upfront design, KU §2.1):
//! the resulting [`KeyRing`] lives in memory only and is handed to every pass and
//! mux of the rip, which never ask a source again.
//!
//! [`KeyParams`] is a thin, already-resolved shape, never re-interpreted here.

use libfreemkv::aacs::trace::ResolutionTrace;
use libfreemkv::keys::{AcquireOptions, DecryptStatus, KeyRing, KeyScope};

/// Already-resolved key configuration, boundary-normalized by the calling
/// shell. Each field's doc says what it means and does NOT mean.
#[derive(Clone, Default)]
pub struct KeyParams {
    /// The local keydb path to consult, or `None` to skip the local source
    /// entirely. The caller has already applied whatever fallback/search
    /// chain or `shellexpand` its shell uses — this module does no further
    /// resolution of the path itself.
    pub keydb_path: Option<String>,
    /// The online key-service URL, or `None` to skip it. One wrong on its face is dropped
    /// here without DNS (see [`key_url_rejection`]); the local source still applies. Its host
    /// is looked up and SSRF-guarded at the first query (J10).
    pub key_url: Option<String>,
    /// Bearer token for the online service, if any.
    pub key_auth: Option<String>,
    /// Skip the local keydb source even when `keydb_path` is `Some` — an
    /// explicit, independent toggle (not re-derived from `keydb_path`).
    pub online_only: bool,
}

/// Build the ordered `KeySource` list, **local-first**: the keydb (unless
/// `online_only`) then the online service (unless its URL is absent or
/// permanently SSRF-rejected). Prints nothing: a dropped URL is a `freemkv::keys`
/// tracing warning and [`key_url_rejection`]'s typed verdict.
///
/// KU J10: no DNS lookup here (a factory build has no Stop). The host is looked up at the
/// first query, on the source's own worker, where the run's Stop (`ctx.halt()`) ends the wait.
/// A lookup with no answer is retried up front until 60 s pass with no answer (J13); one that
/// finds a non-public address is refused.
pub fn key_sources(p: &KeyParams) -> Vec<Box<dyn freemkv_keysources::KeySource>> {
    warn_dropped_url(p);
    sources_quiet(p)
}

// `key_sources` without the dropped-URL warning (a factory warns once, at build).
fn sources_quiet(p: &KeyParams) -> Vec<Box<dyn freemkv_keysources::KeySource>> {
    let mut sources: Vec<Box<dyn freemkv_keysources::KeySource>> = Vec::new();

    if !p.online_only
        && let Some(path) = &p.keydb_path
    {
        // One parsed keydb per path for the whole process, reused by every acquire.
        sources.push(Box::new(freemkv_keysources::KeydbSource::shared(
            path.clone(),
        )));
    }

    if let (Some(url), None) = (&p.key_url, key_url_rejection(p)) {
        sources.push(Box::new(freemkv_keysources::OnlineSource::new(
            url.clone(),
            p.key_auth.clone().unwrap_or_default(),
        )));
    }

    sources
}

// Neither the URL nor the check's text: a URL may carry credentials.
fn warn_dropped_url(p: &KeyParams) {
    if let Some(r) = key_url_rejection(p) {
        tracing::warn!(
            target: "freemkv::keys",
            fault = ?r.fault,
            "key_url dropped by the static check"
        );
    }
}

/// Why [`key_sources`] leaves `p.key_url` out, if it does: the static check's typed verdict
/// (no DNS lookup), for a front-end to localize. `None` when no URL is set or it passes.
pub fn key_url_rejection(p: &KeyParams) -> Option<freemkv_keysources::KeyserverUrlRejection> {
    let url = p.key_url.as_deref()?;
    freemkv_keysources::check_keyserver_url_static(url).err()
}

/// Build the [`libfreemkv::KeySourceFactory`] a rip's [`resolve_for_rip`] calls to build
/// the ordered sources from `p`, with the J10 transient-URL rule of [`key_sources`].
/// A dropped `key_url` is warned once, here, not on every call.
pub fn key_source_factory(p: &KeyParams) -> libfreemkv::KeySourceFactory {
    warn_dropped_url(p);
    let p = p.clone();
    std::sync::Arc::new(move || sources_quiet(&p))
}

/// What a rip writes, which decides what it must decrypt (KU §2.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RipOutput {
    /// MKV / M2TS / MP4 / demux / json / fvi: the selected titles.
    Streams,
    /// A decrypted ISO or folder: every stream file.
    DecryptedImage,
    /// A raw copy (`--raw`, "Keep encrypted"): nothing is decrypted.
    RawImage,
}

/// The [`KeyScope`] a rip of `titles` (indices into `disc.titles`) to `output` resolves
/// (KU §2.5): `Titles(selected)`; for a plain rip with no selection `Titles([0])`, the
/// MainMovie pick with every audio kept (always title 0; `Titles([])` on a disc with no
/// titles), so a rip that prefers another cut by audio language passes that title in
/// `titles`; `WholeDisc` for a decrypted image; `None` for a raw copy, which makes no key call.
pub fn rip_scope(disc: &libfreemkv::Disc, titles: &[usize], output: RipOutput) -> KeyScope {
    match output {
        RipOutput::RawImage => KeyScope::None,
        RipOutput::DecryptedImage => KeyScope::WholeDisc,
        RipOutput::Streams if titles.is_empty() => KeyScope::Titles(main_scope(disc)),
        RipOutput::Streams => KeyScope::Titles(titles.to_vec()),
    }
}

// The titles a key scope covers for the main title with every audio kept: title 0 (none on
// an empty disc). With no language wanted no cut outranks title 0, so no model is needed.
pub(crate) fn main_scope(disc: &libfreemkv::Disc) -> Vec<usize> {
    (!disc.titles.is_empty()).then_some(0).into_iter().collect()
}

/// Resolve a rip's keys ONCE, before any output (KU §2.1, §2.3). `seed` is a set the rip
/// already holds (its keys join the pool first); [`resolve_for_rip_traced`] also returns the
/// walk. `halt` stops the resolve and its retry waits. The sources built for this resolve are
/// dropped when it returns; only a caller that keeps the factory can ask again. The set is
/// memory-only.
///
/// `Err` refuses the rip before any output (E7022/E7032 Missing, E7013, E7026, E7028–30 or
/// E7035–41 the key service, `Halted`).
pub fn resolve_for_rip(
    disc: &libfreemkv::Disc,
    reader: &mut dyn libfreemkv::SectorSource,
    scope: KeyScope,
    sources: &libfreemkv::KeySourceFactory,
    seed: Option<&KeyRing>,
    halt: Option<&libfreemkv::Halt>,
) -> crate::Result<KeyRing> {
    resolve_for_rip_traced(disc, reader, scope, sources, seed, halt).0
}

/// [`resolve_for_rip_traced`] reporting to an open's `progress` (stop design v5 §4.3, T29):
/// each source call holds it `busy()` and hands it out as `ResolveCtx::progress()`.
#[allow(clippy::too_many_arguments)]
pub fn resolve_for_rip_observed(
    disc: &libfreemkv::Disc,
    reader: &mut dyn libfreemkv::SectorSource,
    scope: KeyScope,
    sources: &libfreemkv::KeySourceFactory,
    seed: Option<&KeyRing>,
    halt: Option<&libfreemkv::Halt>,
    progress: &libfreemkv::halt::Liveness,
) -> (crate::Result<KeyRing>, ResolutionTrace) {
    resolve_traced(disc, reader, scope, sources, seed, halt, Some(progress))
}

/// [`resolve_for_rip`], also returning the per-source walk ("keydb > matched disc > online >
/// …") on success AND on a refusal, for the device log and the "why no key" answer. It holds
/// source labels, node outcomes and counts only, never a key, VID or MKB byte.
pub fn resolve_for_rip_traced(
    disc: &libfreemkv::Disc,
    reader: &mut dyn libfreemkv::SectorSource,
    scope: KeyScope,
    sources: &libfreemkv::KeySourceFactory,
    seed: Option<&KeyRing>,
    halt: Option<&libfreemkv::Halt>,
) -> (crate::Result<KeyRing>, ResolutionTrace) {
    resolve_traced(disc, reader, scope, sources, seed, halt, None)
}

// A disc-folder scan failure the caller must see (a Stop, a file changed under the read, an
// OS read error), as opposed to a folder that is not a readable disc.
fn scan_error_surfaces(e: &libfreemkv::Error) -> bool {
    use libfreemkv::Error as E;
    match e {
        E::Halted | E::DirImageFileChanged { .. } => true,
        E::IoError { .. } => !is_not_found(e),
        _ => false,
    }
}

// An OS "not found": a folder that is not a disc, never a read failure.
fn is_not_found(e: &libfreemkv::Error) -> bool {
    matches!(*e, libfreemkv::Error::IoError { source: ref s } if s.kind() == std::io::ErrorKind::NotFound)
}

/// The keys for a loose Blu-ray clip (`m2ts://`), looked up the only way a loose file allows:
/// walk up to its disc folder ([`libfreemkv::disc_root_of`]), scan it, and resolve once over
/// the titles that play the clip (every title when none names it, so an unrelated keyless
/// title can then refuse it). `Ok(None)`: no readable disc structure, no AACS, or an AACS disc
/// whose key file cannot be read (an OS read error is logged as a warning). The clip then
/// reads keyless, and an encrypted one refuses (E7022).
pub fn resolve_loose_clip(
    clip: &std::path::Path,
    sources: &libfreemkv::KeySourceFactory,
    halt: Option<&libfreemkv::Halt>,
) -> (crate::Result<Option<KeyRing>>, ResolutionTrace) {
    let Some(root) = libfreemkv::disc_root_of(clip) else {
        return (Ok(None), ResolutionTrace::new());
    };
    // A folder that is not a readable disc looks up nothing: a clear clip still opens, an
    // encrypted one refuses E7022 in `input()`. A scan that fails on an OS read error (EIO,
    // EACCES) or a changed file, or is stopped (it runs under the run's halt), surfaces.
    let src = crate::ImageSource::Dir(root.clone());
    let scanned = match crate::image::scan_image_halted(&src, halt) {
        Ok((disc, _)) if !disc.needs_key_lookup() => {
            // The clip may be clear, so it is still tried without keys.
            if let Some(e) = disc.aacs_error.as_ref().filter(|e| scan_error_surfaces(e)) {
                tracing::warn!(
                    target: "freemkv::keys",
                    error = %e,
                    "loose clip: the disc's key file cannot be read; an encrypted clip is refused as having no key"
                );
            }
            return (Ok(None), ResolutionTrace::new());
        }
        r => r,
    };
    let (disc, mut reader) = match scanned {
        Ok(d) => d,
        Err(e) if scan_error_surfaces(&e) => return (Err(e), ResolutionTrace::new()),
        Err(e) => {
            tracing::warn!(target: "freemkv::keys", error = %e, "loose clip: disc folder unreadable");
            return (Ok(None), ResolutionTrace::new());
        }
    };
    // The file the path leads to, as `disc_root_of` reads it: a link names no clip.
    let target = std::fs::canonicalize(clip).unwrap_or_else(|_| clip.to_path_buf());
    let stem = target
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let plays =
        |t: &libfreemkv::DiscTitle| t.clips.iter().any(|c| c.clip_id.eq_ignore_ascii_case(stem));
    let mut titles: Vec<usize> = (0..disc.titles.len())
        .filter(|&i| plays(&disc.titles[i]))
        .collect();
    if titles.is_empty() {
        titles = (0..disc.titles.len()).collect();
    }
    let scope = KeyScope::Titles(titles);
    let (set, trace) = resolve_traced(&disc, reader.as_mut(), scope, sources, None, halt, None);
    (set.map(Some), trace)
}

#[allow(clippy::too_many_arguments)]
fn resolve_traced(
    disc: &libfreemkv::Disc,
    reader: &mut dyn libfreemkv::SectorSource,
    scope: KeyScope,
    sources: &libfreemkv::KeySourceFactory,
    seed: Option<&KeyRing>,
    halt: Option<&libfreemkv::Halt>,
    progress: Option<&libfreemkv::halt::Liveness>,
) -> (crate::Result<KeyRing>, ResolutionTrace) {
    let scope_log = format!("{scope:?}");
    let walk = std::sync::Mutex::new(ResolutionTrace::new());
    let req = Acquire {
        seed,
        vid: None,
        halt,
        progress,
    };
    let r = acquire(disc, reader, &scope, sources, req, &walk)
        .map(|r| r.keys)
        .map_err(|(e, _)| e);
    let walk = walk.into_inner().unwrap_or_else(|e| e.into_inner());
    match &r {
        Ok(keys) => log_status(keys, &scope_log),
        Err(e) => tracing::info!(
            target: "freemkv::keys",
            error = %e,
            scope = scope_log,
            walk = ?walk.keys,
            "keys: refused up front"
        ),
    }
    (r, walk)
}

// What one acquisition is asked with, beyond the disc and its scope.
#[derive(Default)]
pub(crate) struct Acquire<'a> {
    pub(crate) seed: Option<&'a KeyRing>,
    pub(crate) vid: Option<[u8; 16]>,
    pub(crate) halt: Option<&'a libfreemkv::Halt>,
    pub(crate) progress: Option<&'a libfreemkv::halt::Liveness>,
}

// The engine's one key acquisition (drive and image rips alike): evidence from the scanned
// disc over its raw reader, then `KeyRing::acquire`. `Err` carries whether a VID would
// have helped (KU J23).
pub(crate) fn acquire(
    disc: &libfreemkv::Disc,
    reader: &mut dyn libfreemkv::SectorSource,
    scope: &KeyScope,
    sources: &libfreemkv::KeySourceFactory,
    req: Acquire<'_>,
    walk: &std::sync::Mutex<ResolutionTrace>,
) -> Result<libfreemkv::keys::KeyResolution, (libfreemkv::Error, bool)> {
    let help = std::sync::atomic::AtomicBool::new(false);
    let opts = AcquireOptions {
        seed: req.seed,
        vid: req.vid,
        vid_would_help: Some(&help),
        trace: Some(walk),
        liveness: req.progress,
    };
    let ctx = libfreemkv::Ctx::new(req.halt.cloned().unwrap_or_default());
    KeyRing::acquire_for_disc(disc, reader, scope.clone(), sources, opts, &ctx)
        .map_err(|e| (e, help.load(std::sync::atomic::Ordering::SeqCst)))
}

// The qa key log line (KU §7.6): counts only, never a key or the VID.
pub(crate) fn log_status(keys: &KeyRing, scope: &str) {
    let st = keys.status();
    tracing::info!(
        target: "freemkv::keys",
        requests = st.requests,
        scope,
        keyed = st.keyed,
        clear = st.clear,
        lazy = st.lazy,
        forensic = ?st.forensic,
        declared = ?st.declared,
        "keys: resolved up front"
    );
}

/// Whether `disc` can be decrypted from the rip's `set` (KU §12.2: `Ready`, Missing as
/// `AacsKeysMissing`, `ForensicPending`); CSS and clear discs as the library reads them.
pub fn key_status(disc: &libfreemkv::Disc, set: &KeyRing) -> DecryptStatus {
    libfreemkv::keys::decrypt_status(disc, Some(set))
}

/// Whether `set` keys `scope` of `disc`: a set for this disc that covers `scope`, and an
/// AACS set when the scope reads an AACS disc's titles (`covers` alone holds for any
/// non-AACS set).
pub fn covers_scope(set: &KeyRing, disc: &libfreemkv::Disc, scope: &KeyScope) -> bool {
    set.is_for(&disc.media_id()) && scope_keyed(set, disc, scope)
}

// `covers_scope` without the identity check, for a set already bound to `disc`.
pub(crate) fn scope_keyed(set: &KeyRing, disc: &libfreemkv::Disc, scope: &KeyScope) -> bool {
    let aacs_needed = disc.needs_key_lookup() && *scope != KeyScope::None;
    (set.is_aacs() || !aacs_needed) && set.covers(scope)
}

/// The drive handshake's host certificates from the keydb at `path`; `None` when it
/// yields none (missing, unreadable, or certificate-free).
pub fn drive_credentials(path: &std::path::Path) -> Option<libfreemkv::DriveCredentials> {
    drive_credentials_with(path, &libfreemkv::Halt::new())
}

/// [`drive_credentials`] under a Stop, which ends the wait for a keydb on a pipe. A stopped
/// read is `None`: the scan the caller starts next, under the same `halt`, ends `Halted`.
pub fn drive_credentials_with(
    path: &std::path::Path,
    halt: &libfreemkv::Halt,
) -> Option<libfreemkv::DriveCredentials> {
    use freemkv_keysources::KeySource as _;
    let keydb = freemkv_keysources::KeydbSource::shared(path);
    // Only a Stop is an error here; an unusable keydb is an empty list.
    let host_certs = keydb.host_certs_with_halt(None, Some(halt)).ok()?;
    (!host_certs.is_empty()).then_some(libfreemkv::DriveCredentials { host_certs })
}

/// Which key source won, from a resolution trace: the source of the last
/// [`libfreemkv::aacs::trace::KeyOutcome::Resolved`] step, or `None` if nothing resolved. A
/// step resolves when a source returns keys, before they are proven, and a later source is
/// asked only when the earlier keys did not open something.
pub fn won_source(trace: &libfreemkv::aacs::trace::ResolutionTrace) -> Option<String> {
    trace
        .keys
        .iter()
        .rfind(|step| step.outcome == libfreemkv::aacs::trace::KeyOutcome::Resolved)
        .map(|step| step.who.clone())
}

#[cfg(test)]
#[path = "keys_tests.rs"]
mod tests;
