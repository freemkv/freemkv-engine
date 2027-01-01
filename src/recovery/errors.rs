//! Read-failure classification for the recovery passes: what is disc damage, what is fatal,
//! and what error ends a pass.

use crate::engine_halt::EngineHalt;
use libfreemkv::error::{Error, Result};
use libfreemkv::extract_scsi_context;

#[cfg(doc)]
use super::mapfile;
use super::read_error;

/// A genuine read fault — the drive answered with a status/sense, or the
/// transport died under it. Everything else (a decrypt refusal, a contract
/// violation, a terminated source) is not disc damage.
pub(crate) fn is_read_fault(err: &Error) -> bool {
    matches!(
        err,
        Error::ScsiError { .. }
            | Error::DiscRead { .. }
            | Error::IoError { .. }
            | Error::DeviceNotFound { .. }
    )
}

// A read that fails while a pass is set up is the Stop's, once one was asked for: nothing has
// been written, and the image resumes.
pub(super) fn setup_fault(e: Error, halt: &EngineHalt<'_>) -> Error {
    if halt.is_cancelled() && is_read_fault(&e) {
        Error::Halted
    } else {
        e
    }
}

/// A read refused because no held key opens it: E7022, or E7032 from a reader that stops on one.
/// The image passes' own reader does not: it blanks such a unit and counts it (see
/// [`mapfile::Mapfile::blanked`]). Fatal in every pass, but for a patch's warm-up read, which
/// writes nothing: never retried, skipped or counted as damage.
/// Not asked here, but as fatal: E7013, which that reader still answers for a unit split by its
/// file's extents, and for a wrong forensic key or a Title Key not held. A pass cannot tell
/// these apart.
pub(crate) fn is_key_stop(err: &Error) -> bool {
    matches!(err, Error::NoDiscKey { .. } | Error::WholeDiscKeyMissing)
}

/// Whether a failed read may enter damage handling. The sweep takes `Halted` as a stop
/// before asking; `section_recover` leaves the span bad and its handler's halt check ends
/// the chain `Halted` (a Fatal there would turn a patch Stop into `Err(Halted)`).
pub(crate) fn is_damage_candidate(err: &Error) -> bool {
    !is_key_stop(err) && (is_read_fault(err) || matches!(err, Error::Halted))
}

/// Label the error that aborted a pass at `block_lba`.
///
/// Only a disc/medium read fault becomes [`Error::DiscRead`] (E6000,
/// "disc may be dirty — clean it"); a changed or missing disc is E4000, and dead-bus
/// transport faults and every other error keep their own code.
pub(super) fn classify_pass_abort(err: Error, block_lba: u32) -> Error {
    match err {
        // The disc was changed or taken out, or the drive was reset: not a dirty disc.
        e if read_error::medium_absent(&e)
            || e.scsi_sense().is_some_and(|s| s.is_unit_attention()) =>
        {
            let (status, sense) = extract_scsi_context(&e);
            Error::ScsiError {
                opcode: libfreemkv::scsi::SCSI_READ_10,
                status,
                sense,
            }
        }
        // Already a DiscRead: its sector is the source's own (at least as
        // precise as the batch start) and a `None` status must stay `None`.
        e @ Error::DiscRead { .. } => e,
        // Dead-bus / disconnected-drive fault: keep E4000/E5000/E1000 intact.
        e if e.is_scsi_transport_failure() => e,
        // A raw SCSI read fault, re-anchored to the block we were reading.
        e if is_read_fault(&e) => {
            let (status, sense) = extract_scsi_context(&e);
            Error::DiscRead {
                sector: block_lba as u64,
                status: Some(status),
                sense,
            }
        }
        // A decrypt refusal, a halt, a contract violation: the cause IS the
        // error. Surface it so the real code reaches the user and the logs.
        other => other,
    }
}

// A SHORT transfer is a FAILED read, never a partial success.
pub(super) fn require_full_read(
    result: Result<usize>,
    requested: usize,
    lba: u32,
) -> Result<usize> {
    match result {
        Ok(n) if n == requested => Ok(n),
        Ok(n) => {
            // Mirror `Drive::read_one`'s WARN on the same event, so a hit here isn't
            // indistinguishable in the log from an ordinary bad sector. `status`/
            // `sense` are None: read succeeded, so `transferred` vs `expected` is it.
            tracing::warn!(
                target: "freemkv::disc",
                lba,
                transferred = n,
                expected = requested,
                code = libfreemkv::error::E_DISC_READ,
                "read returned success with a residual underrun; refusing the short transfer"
            );
            Err(Error::DiscRead {
                sector: lba as u64,
                status: None,
                sense: None,
            })
        }
        other => other,
    }
}
