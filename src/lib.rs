//! Shared rip orchestration and recovery strategy for freemkv front-ends.
//!
//! [`libfreemkv`] provides drive access, parsing, decryption and muxing. This crate owns a rip:
//! a front end describes it as a [`Plan`], starts it with [`run()`] or, when it already holds
//! the source or the keys, [`run_with`], and gets a [`Report`]. Progress, log lines and Cancel go
//! through its [`Sink`]. [`preflight()`] is the question "can this run".
//! `USING_THE_ENGINE.md` is the guide.

// App-layer (unlike libfreemkv): may carry English diagnostic text; front-ends localize via the
// message + code carried on events.
// `deny`, not `forbid`: the Windows calls in `keep_awake` and `image_scan` are the only FFI.
#![deny(unsafe_code)]

pub mod drive;
pub mod drive_info;
mod engine_halt;
mod extract;
mod image;
mod image_scan;
mod job;
mod keep_awake;
pub use keep_awake::KeepAwake;
pub mod keys;
pub mod metadata;
mod multipass;
mod mux;
mod outcome;
mod plan;
mod preflight;
mod presentation;
mod selection;
pub use selection::{
    Alternate, Resolved, SelectionModel, SelectionReview, SelectionReviewReason, Suggestion,
};
// The recovery strategy (sweep/patch/mapfile/read_error/section_recover).
mod recovery;

// Recovery primitives. `multipass_rip` drives
// sweep/patch for the common case; a consumer that must interleave its own
// work between passes (staging, resume, a watchdog) drives them directly.
pub use recovery::mapfile::{MapStats, Mapfile, SectorStatus, mapfile_path_for, vid_fingerprint};
pub use recovery::{
    CopyOptions, CopyResult, PatchOptions, PatchOutcome, SweepOptions,
    bytes_bad_in_title_from_mapfile, copy, copy_with, ensure_titles_staged, ensure_whole_image,
    patch, patch_with, progress_snapshot_from_mapfile, sweep, sweep_scoped, sweep_with,
};
#[cfg(test)]
mod ku_image_tests;
#[cfg(test)]
mod parity_tests;
mod remux;
mod resolve;
mod run;
mod sink;
mod speed;
mod streams;
#[cfg(test)]
mod test_fixtures;

pub use drive_info::{CapturedFeature, DriveCapture, capture_drive_data, mask_bytes, mask_string};
pub use engine_halt::{EngineHalt, EngineOutcome};
pub use extract::{extract_tree, extract_tree_with};
pub use image::{
    ImageSource, KeyInput, OpenImageOptions, OpenedImage, error_code, open_image, open_image_with,
    open_image_with_traced, parse_error_code, scan_image, stream_info,
};
pub use image_scan::ImageScan;
pub use job::{Job, RipMode, Selection, StreamChoice, StreamFilter};
pub use keys::{KeyParams, key_source_factory, key_sources, resolve_loose_clip};
pub use multipass::{
    AfterWedge, LossVerdict, MultipassOpts, MultipassResult, OnPatchFailure, PassHost, PassPlan,
    PatchDecision, ReaderHost, abort_lost_bytes, abort_lost_ms, bad_sector_statuses,
    classify_damage, effective_abort_secs, end_of_recovery_promotion, loss_aborts, loss_verdict,
    mkv_staging_scope, multipass_rip, multipass_rip_staged, multipass_rip_with,
    patch_made_progress, patch_pass_decision, plan_passes, pre_pass_converged, scope_bad_bytes,
    scope_converged, should_abort_for_loss, title_bytes_per_sec,
};
pub use mux::{
    RipOutcome, TitleAction, TitleError, TitleResult, classify_title_error, decide_title,
    mux_title, open_scan, open_scan_from, open_scan_with, resolve_selection, run_episodes,
    run_titles, run_titles_with,
};
pub use outcome::{DamageSeverity, Outcome, RipFile};
pub use plan::{Held, KeyParamsData, Output, Plan, Report, RunWith, TitleOptions, run, run_with};
pub use preflight::{Preflight, Reason, preflight};
pub use remux::{
    MuxPlan, RemuxJob, RemuxReport, RemuxUnpublished, mux_image_titles, mux_image_titles_with,
    mux_options, remux_iso, remux_iso_with, verify_mkv,
};
pub use run::recover_to_iso;
pub use sink::{Event, Level, NoopSink, Progress, RecoveryEvent, Sink};
pub use speed::SpeedEstimator;
pub use streams::{
    StreamSelError, SubtitleFilter, UnmatchedClass, canonical_language_code, is_language_tag,
    resolve_stream_selection, resolve_stream_selection_forced,
};

// The library's types a front end meets in this API, so that it can depend on the engine alone.
pub use libfreemkv::aacs::trace::ResolutionTrace;
pub use libfreemkv::halt::Liveness;
pub use libfreemkv::keys::{DecryptStatus, KeyRing, KeyScope};
pub use libfreemkv::progress::PassProgress;
pub use libfreemkv::whole_disc::DecryptedNames;
pub use libfreemkv::{
    AudioStream, Codec, DeviceTarget, Disc, DiscFormat, DiscSession, DiscTitle, DriveCredentials,
    Error, Events, ExtractResult, Halt, KeySource, KeySourceFactory, MuxOutcome, PidFilter,
    Resolution, ScannedTitle, SectorSource, Stream, StreamSelection, SubtitleStream, VideoStream,
};

/// The recovery steps and decision rules [`run_with`] is made of, for tests here and in the front
/// ends. Only with the feature `test-util`, which no release build turns on.
#[cfg(feature = "test-util")]
pub mod test_api {
    pub use crate::multipass::{
        abort_lost_bytes, loss_aborts, multipass_rip, multipass_rip_staged, multipass_rip_with,
        should_abort_for_loss,
    };
    pub use crate::mux::{TitleAction, decide_title};
    pub use crate::recovery::{
        CopyOptions, PatchOptions, PatchOutcome, SweepOptions, copy, copy_with, patch, patch_with,
        sweep, sweep_scoped, sweep_with,
    };
    pub use crate::remux::remux_iso_with;
}

/// The engine's result type. Errors are [`libfreemkv::Error`] — a typed enum
/// with a numeric `code()` and no English text — so front-ends map codes to
/// localized messages exactly as they do for the library.
pub type Result<T> = std::result::Result<T, libfreemkv::Error>;

// `None` for a file that is not there. Only NotFound means that: EIO, ESTALE and permission
// errors stay errors, so a flaky mount never reads as an empty folder.
pub(crate) fn if_found<T>(r: std::io::Result<T>) -> std::io::Result<Option<T>> {
    match r {
        Ok(found) => Ok(Some(found)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}
