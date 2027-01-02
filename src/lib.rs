//! Everything that happens with a disc: open it, find its keys, read, recover and convert it.
//!
//! The front ends of freemkv are built on this crate. One describes a rip as a [`Plan`], starts
//! it with [`run()`] or, when it already holds the source or the keys, [`run_with`], and gets a
//! [`Report`]. Progress, log lines and Cancel go through its [`Sink`]. [`preflight()`] is the
//! question "can this run". `USING_THE_ENGINE.md` is the guide.
//!
//! Below that, [`Disc`] is a scanned disc, [`KeyRing`] holds its keys, [`mux_url`] converts one
//! URL to another, and [`Ctx`] carries the Stop and the events of such a call:
//!
//! ```no_run
//! # fn run() -> std::io::Result<()> {
//! let opts = freemkv_engine::MuxOptions::default();
//! let ctx = freemkv_engine::Ctx::default();
//! let done = freemkv_engine::mux_url("iso://disc.iso", None, "mkv://Movie.mkv", &opts, &ctx)?;
//! // Streams the output could not carry are named, never dropped in silence.
//! assert!(done.completed && done.undelivered_streams.is_empty());
//! # Ok(())
//! # }
//! ```
//!
//! The formats and the drive are crates of their own: `drive`, `css`, `aacs`, `udf`, `menus`,
//! `titles`, `packetizer`, `mpeg`, `mkv` and `mp4`. Errors are [`Error`], an enum with a numeric
//! `code()`: a front end maps the codes to messages in the user's language.

// `deny`, not `forbid`: system calls are in `io` and `platform`, and two in `keep_awake` and
// `image_scan`.
#![deny(unsafe_code)]

// The fixtures shared with `tests/` name this crate as its users do.
#[cfg(test)]
extern crate self as freemkv_engine;

/// The version every freemkv program reports, and the files it writes name.
///
/// Built from two build-time values of `build.rs`: the package version, which the
/// `FREEMKV_BUILD_LABEL` env overrides, and the git short hash. The CLI's `--version`, the MKV
/// writing-application field and the FVI generator tag all derive from this constant.
pub const VERSION_LABEL: &str = concat!(env!("FREEMKV_VERSION"), env!("GIT_SUFFIX"));

/// The writing application of an MKV file: `"freemkv <version> (g<hash>)"`.
#[cfg(any(test, not(feature = "test-util")))]
pub(crate) const MUX_APP: &str = concat!("freemkv ", env!("FREEMKV_VERSION"), env!("GIT_SUFFIX"));

// ── The disc: drives, reading, keys, decryption, conversion ─────────────────
pub mod aacs;
pub(crate) mod bytes;
pub mod consts;
pub mod css;
pub mod ctx;
pub mod decrypt;
pub mod diag;
pub mod dirimage;
pub mod disc;
pub mod drive;
pub mod error;
mod error_from;
pub mod event;
#[allow(unsafe_code)]
pub mod io;
pub mod keys;
pub mod keysource;
pub mod mux;
pub mod pes;
#[allow(unsafe_code)]
pub(crate) mod platform;
pub mod progress;
pub mod sector;
pub mod session;
pub(crate) mod udf;
pub(crate) mod unlock_bridge;
pub mod whole_disc;

pub use ::aacs::hex;
pub use ::drive::{halt, scsi};
pub(crate) use titles::clpi;
#[cfg(test)]
pub(crate) use titles::ifo;
pub use titles::labels;

// ── A rip: its plan, recovery and outcome ───────────────────────────────────
pub mod drive_info;
mod engine_halt;
pub(crate) use engine_halt::EngineHalt;
mod image;
mod image_scan;
mod job;
mod keep_awake;
pub use keep_awake::KeepAwake;
pub mod metadata;
mod multipass;
mod outcome;
mod plan;
mod preflight;
mod presentation;
// The recovery strategy (sweep/patch/mapfile/read_error/section_recover).
mod recovery;
mod remux;
mod resolve;
mod rip_titles;
mod run;
mod selection;
mod sink;
mod speed;
mod streams;

// ── Tests ───────────────────────────────────────────────────────────────────
#[cfg(test)]
mod harness;
#[cfg(test)]
mod ku_image_tests;
#[cfg(test)]
mod parity_tests;
#[cfg(any(test, feature = "test-util"))]
pub mod spec;
#[cfg(test)]
mod sweep;
#[cfg(any(test, feature = "test-util"))]
pub mod test_api;
// The unit tests name them at the root.
#[cfg(test)]
use test_api::*;
#[cfg(test)]
mod test_fixtures;
#[cfg(any(test, feature = "test-util"))]
pub mod test_util;
#[cfg(test)]
pub(crate) mod testlog;

pub use ::drive::DriveId;
pub use aacs::trace::{KeyOrigin, ResolutionTrace};
pub use ctx::{Ctx, Diag, LossReport, Stats};
pub use dirimage::DirImage;
pub use disc::{
    AacsFacts, AacsState, AudioChannels, AudioStream, BusRoute, Clip, ClipId, Codec, ColorSpace,
    ContentFormat, Disc, DiscFormat, DiscId, DiscTitle, DriveCredentials, Extent, ExtractOptions,
    ExtractResult, FileResult, FrameRate, HdrFormat, LabelPurpose, LabelQualifier, Lang, LayerMap,
    ProtectionLabel, Resolution, SampleRate, ScanOptions, Stream, SubtitleStream, TrackPath,
    VideoStream, imgburn_dvd_descriptor,
};
pub use drive::{Drive, DriveStatus, extract_scsi_context, find_drive};
pub use drive_info::{CapturedFeature, DriveCapture, capture_drive_data, mask_bytes, mask_string};
pub use error::{
    Error, RemuxVerifyKind, Result, error_code, is_disc_level_no_key, is_halt,
    is_skippable_title_stub,
};
pub use event::{BatchSizeReason, Events, NoEvents};
pub use halt::{Halt, Liveness};
pub use image::{
    ImageSource, KeyInput, OpenImageOptions, OpenedImage, open_image, open_image_with,
    open_image_with_traced, parse_error_code, scan_image, stream_info,
};
pub use image_scan::ImageScan;
pub use job::{Job, Selection, StreamChoice, StreamFilter};
pub use keys::{
    DecryptStatus, KeyParams, KeyRing, KeyScope, key_source_factory, key_sources,
    resolve_loose_clip,
};
pub use keysource::{DiscInputs, KeySource, read_encrypted_units};
pub use multipass::{
    AfterWedge, LossVerdict, MultipassOpts, MultipassResult, OnPatchFailure, PassHost, PassPlan,
    PatchDecision, abort_lost_ms, bad_sector_statuses, classify_damage, effective_abort_secs,
    end_of_recovery_promotion, loss_verdict, mkv_staging_scope, patch_made_progress,
    patch_pass_decision, plan_passes, pre_pass_converged, scope_bad_bytes, scope_converged,
    title_bytes_per_sec,
};
pub use mux::select::{PidFilter, StreamSelection};
pub use mux::{
    FitReport, InputOptions, M2tsStream, Medium, MkvProbe, MkvProbeTrack, MkvStream, MkvTrackKind,
    Mp4Sink, MuxOptions, MuxOutcome, NetworkStream, NullStream, ScannedTitle, SchemeInfo, SinkCaps,
    SinkKind, SkipReason, Source, SourceInfo, SourceKind, StdioStream, StreamUrl, UrlTarget,
    WriteSeek, disc_root_of, fit_report, input, mp4_fit_report, mux_url, mux_with_keys,
    open_source, output, parse_freemkv_version, parse_url, probe_mkv, probe_mkv_with_cues,
};
pub use outcome::{DamageSeverity, Outcome, RipFile};
pub use pes::{PesFrame, PesSink, PesSource};
pub use plan::{Held, KeyParamsData, Output, Plan, Report, RunWith, TitleOptions, run, run_with};
pub use preflight::{Preflight, Reason, preflight};
pub use progress::PassProgress;
pub use recovery::mapfile::{MapStats, Mapfile, SectorStatus, mapfile_path_for, vid_fingerprint};
pub use recovery::{
    CopyResult, bytes_bad_in_title_from_mapfile, ensure_titles_staged, ensure_whole_image,
    progress_snapshot_from_mapfile,
};
pub use remux::{
    MuxPlan, RemuxJob, RemuxReport, RemuxUnpublished, mux_image_titles, mux_options, remux_iso,
};
pub use rip_titles::{
    RipOutcome, TitleError, TitleResult, classify_title_error, mux_title, open_scan,
    open_scan_from, resolve_selection, run_episodes, run_titles, run_titles_with,
};
pub use scsi::{
    DiscPresence, DriveInfo, PresenceProbe, ScsiSense, ScsiTransport, SenseFamily, disc_presence,
    disc_presence_probe, drive_has_disc, drive_info, list_drives,
};
pub use sector::{DecryptingSectorSource, FileSectorSource, SectorSource};
pub use selection::{
    Alternate, Resolved, SelectionModel, SelectionReview, SelectionReviewReason, Suggestion,
};
pub use session::{
    DeviceTarget, DiscSession, Finish, KeySourceFactory, KeySpec, scan_dir, scan_iso,
};
pub use sink::{Event, Level, NoopSink, Progress, RecoveryEvent, Sink};
pub use speed::SpeedEstimator;
pub use streams::{
    StreamSelError, SubtitleFilter, UnmatchedClass, canonical_language_code, is_language_tag,
    resolve_stream_selection, resolve_stream_selection_forced,
};
pub use udf::{UdfFs, read_filesystem};
pub use unlock_bridge::{claimed_by, init_drive};
pub use whole_disc::DecryptedNames;

// `None` for a file that is not there. Only NotFound means that: EIO, ESTALE and permission
// errors stay errors, so a flaky mount never reads as an empty folder.
pub(crate) fn if_found<T>(r: std::io::Result<T>) -> std::io::Result<Option<T>> {
    match r {
        Ok(found) => Ok(Some(found)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}
