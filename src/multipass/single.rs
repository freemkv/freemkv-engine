//! The single-pass recovery (`max_passes == 0`).

use super::decisions::pass_should_decrypt;
use super::loss::{bad_sector_count, classify_damage, stopped_severity};
use super::titles::{measured_titles, missing_in, scoped_bad_sectors, titles_map};
use super::{MultipassOpts, MultipassResult, SECTOR_BYTES, bad_sector_statuses};
use crate::job::Job;
use crate::recovery::{CopyOptions, SweepOptions};
use crate::run::ProgressBridge;
use crate::sink::Sink;

// The single-pass recovery (`max_passes == 0`): one `copy` dispatch, or one sweep for a
// scoped pass or `resume_sweep: Some(false)`. No retry loop, no abort gate.
#[allow(clippy::too_many_arguments)]
pub(super) fn single_pass(
    disc: &libfreemkv::Disc,
    reader: &mut dyn libfreemkv::SectorSource,
    iso_path: &std::path::Path,
    job: &Job,
    opts: &MultipassOpts,
    scope: Option<&[(u32, u32)]>,
    main_title: Option<usize>,
    sink: &dyn Sink,
    halt: &crate::EngineHalt<'_>,
) -> crate::Result<MultipassResult> {
    let bridge = ProgressBridge::new(sink);
    let copy_opts = CopyOptions {
        decrypt: pass_should_decrypt(job.raw),
        multipass: false,
        progress: Some(&bridge),
        halt: None,
        keys: job.keys.clone(),
    };
    let cr = match (scope, opts.resume_sweep) {
        // `copy` is the iso:// path: it resumes what the mapfile allows.
        (None, None | Some(true)) => {
            crate::recovery::copy_titled(disc, reader, iso_path, &copy_opts, halt, main_title)?
        }
        // A scoped pass resumes its own staging; `Some(false)` reads everything again.
        (scope, resume) => {
            let sweep_opts = SweepOptions {
                decrypt: copy_opts.decrypt,
                // With no map there is nothing to resume; a failed stat must not say so.
                resume: resume.unwrap_or(true)
                    && disc
                        .mapfile_for(iso_path)
                        .try_exists()
                        .map_err(libfreemkv::Error::from)?,
                batch_sectors: None,
                skip_on_error: false,
                progress: copy_opts.progress,
                halt: copy_opts.halt.clone(),
                keys: copy_opts.keys.clone(),
            };
            let scope = scope.map(crate::recovery::sector_scope_to_bytes);
            crate::recovery::sweep_titled(
                disc,
                reader,
                iso_path,
                &sweep_opts,
                scope,
                halt,
                main_title,
            )?
        }
    };
    // Clean is a claim about the DISC, not the plan. `bytes_pending` is safe here (unlike
    // the aggregate `bad_sector_count` forbids): every un-halted route has read all it
    // covers (the disc, or its scope), so what is pending is retryable damage.
    let covered = bad_sector_count(cr.bytes_unreadable, cr.bytes_pending);
    // A stopped pass is not complete whatever its map says, and its output may hang.
    let map = match scope {
        Some(_) if !cr.halted => titles_map(&disc.mapfile_for(iso_path), sink),
        _ => None,
    };
    let (titles_read, bad_sectors) = match (scope, map) {
        (None, _) => (true, covered),
        (Some(_), None) => (false, covered.max(1)),
        (Some(asked), Some(map)) => {
            let empty = libfreemkv::DiscTitle::empty();
            let titles = measured_titles(disc, job, &empty);
            let asked = crate::recovery::sector_scope_to_bytes(asked);
            let own = bad_sector_statuses();
            let bad = scoped_bad_sectors(&map, &asked, &own, &titles, false);
            (missing_in(&map, &titles) == 0, bad.max(covered))
        }
    };
    // Undecryptable units are damage to score, though no pass can recover them.
    let bad_sectors = bad_sectors.saturating_add(halt.blanked_bytes() / SECTOR_BYTES);
    Ok(MultipassResult {
        unreadable_bytes: cr.bytes_unreadable,
        pending_bytes: cr.bytes_pending,
        good_bytes: cr.bytes_good,
        // Single-pass never runs the end-of-recovery loss gate, so a flat
        // 0.0 would falsely claim "no playback lost" beside real damage.
        // NaN marks it unquantified — except zero bad sectors, genuinely 0.0.
        main_lost_ms: if bad_sectors == 0 { 0.0 } else { f64::NAN },
        // Un-halted, all it covers was read: what is pending is retryable damage.
        lost_bytes: cr.bytes_unreadable
            + match cr.halted {
                true => halt.retryable(),
                false => cr.bytes_pending,
            },
        // Severity comes from the SECTOR count, which single-pass knows.
        // NaN would wrongly escalate to Serious via `classify_damage`'s
        // fail-safe (right for the abort gate; single-pass has none).
        severity: if cr.halted {
            stopped_severity(halt, cr.bytes_unreadable, cr.bytes_pending)
        } else {
            classify_damage(bad_sectors, 0.0)
        },
        passes: 1,
        aborted_for_loss: false,
        halted: cr.halted,
        // Single-pass has no patch stage, so no transport-fault exit to
        // report: `recovery::copy` aborts the pass on a bridge crash
        // rather than continuing past it.
        wedged: false,
        complete: cr.complete && titles_read,
    })
}
