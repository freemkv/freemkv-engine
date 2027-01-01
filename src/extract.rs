//! `extract_tree` — shared orchestration around `Disc::extract_tree`.
//!
//! Bridges a shell's cooperative-cancel `Sink` into the `Halt` token `Disc::extract_tree`
//! polls, and hands back the per-file + aggregate [`libfreemkv::ExtractResult`] for the caller
//! to render. Used by both the CLI's `dir://` destination and the desktop GUI's "decrypted
//! folder" output. Nothing here prints, formats a locale string, or picks an exit code — those
//! stay in the shell.

use crate::sink::Sink;
use std::path::Path;

/// [`extract_tree_with`] with no key set: for a disc without AACS. An AACS disc is refused
/// (E7022).
pub fn extract_tree(
    disc: &libfreemkv::Disc,
    reader: &mut dyn libfreemkv::SectorSource,
    dest: &Path,
    force: bool,
    sink: &dyn Sink,
) -> crate::Result<libfreemkv::ExtractResult> {
    extract_tree_with(disc, reader, dest, force, None, sink)
}

/// Extract `disc`'s decrypted UDF file tree to `dest`, reading every AACS file through
/// `keys` (a `WholeDisc` set). An AACS disc with no set is refused (E7022). A readable unit
/// no held key opens does not stop the run: it is written as zeros and counted in
/// `bytes_unreadable`, and `complete` is false.
///
/// Without `force` a non-empty `dest` is refused. `sink` gets the whole tree's bytes as
/// [`Sink::progress`] (pass `"extract"`); its [`Sink::should_cancel`] can stop mid-file,
/// leaving `<name>.partial` and reporting `halted`.
pub fn extract_tree_with(
    disc: &libfreemkv::Disc,
    reader: &mut dyn libfreemkv::SectorSource,
    dest: &Path,
    force: bool,
    keys: Option<&libfreemkv::keys::KeyRing>,
    sink: &dyn Sink,
) -> crate::Result<libfreemkv::ExtractResult> {
    let _awake = crate::KeepAwake::acquire();
    crate::resolve::ensure_decryptable_with(disc, false, keys)?;
    // One should_cancel → halt bridge for the whole engine (see `with_cancel_watcher`), so
    // cancelling even a small extraction is deterministic. Both shells poll the result.
    crate::run::with_cancel_watcher(sink, |halt| {
        let opts = libfreemkv::ExtractOptions { force, keys };
        let halt = libfreemkv::Halt::from_arc(halt.clone());
        crate::run::with_pass_events(sink, None, &halt, |ctx| {
            disc.extract_tree(reader, dest, &opts, ctx)
        })
    })
}

#[cfg(test)]
#[path = "extract_tests.rs"]
mod tests;
