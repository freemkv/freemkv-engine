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
pub(crate) use engine_halt::EngineHalt;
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

pub use recovery::mapfile::{MapStats, Mapfile, SectorStatus, mapfile_path_for, vid_fingerprint};
pub use recovery::{
    CopyResult, bytes_bad_in_title_from_mapfile, ensure_titles_staged, ensure_whole_image,
    progress_snapshot_from_mapfile,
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
#[cfg(any(test, feature = "test-util"))]
pub mod test_api;
// The unit tests name them at the root.
#[cfg(test)]
use test_api::*;
#[cfg(test)]
mod test_fixtures;

pub use drive_info::{CapturedFeature, DriveCapture, capture_drive_data, mask_bytes, mask_string};
pub use image::{
    ImageSource, KeyInput, OpenImageOptions, OpenedImage, error_code, open_image, open_image_with,
    open_image_with_traced, parse_error_code, scan_image, stream_info,
};
pub use image_scan::ImageScan;
pub use job::{Job, Selection, StreamChoice, StreamFilter};
pub use keys::{KeyParams, key_source_factory, key_sources, resolve_loose_clip};
pub use multipass::{
    AfterWedge, LossVerdict, MultipassOpts, MultipassResult, OnPatchFailure, PassHost, PassPlan,
    PatchDecision, abort_lost_ms, bad_sector_statuses, classify_damage, effective_abort_secs,
    end_of_recovery_promotion, loss_verdict, mkv_staging_scope, patch_made_progress,
    patch_pass_decision, plan_passes, pre_pass_converged, scope_bad_bytes, scope_converged,
    title_bytes_per_sec,
};
pub use mux::{
    RipOutcome, TitleError, TitleResult, classify_title_error, mux_title, open_scan,
    open_scan_from, resolve_selection, run_episodes, run_titles, run_titles_with,
};
pub use outcome::{DamageSeverity, Outcome, RipFile};
pub use plan::{Held, KeyParamsData, Output, Plan, Report, RunWith, TitleOptions, run, run_with};
pub use preflight::{Preflight, Reason, preflight};
pub use remux::{
    MuxPlan, RemuxJob, RemuxReport, RemuxUnpublished, mux_image_titles, mux_options, remux_iso,
};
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
