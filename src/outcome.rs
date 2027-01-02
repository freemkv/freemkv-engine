//! What a rip produced.

/// Coarse damage tier for a finished or in-progress rip. Maps the observable
/// signals (bad sector count + lost wallclock playback time) onto a small
/// discrete classification so UIs can render a colored badge and operators can
/// decide whether to rescan / replug / accept. Produced by
/// [`crate::classify_damage`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DamageSeverity {
    /// No bad sectors at all.
    Clean,
    /// 1–50 bad sectors AND under 1 s lost. Likely unnoticeable.
    Cosmetic,
    /// 51–499 sectors, OR 1 s up to (not including) 30 s lost. Visible
    /// artifacts possible.
    Moderate,
    /// 500 or more sectors, OR 30 s or more lost — or a loss that could not be
    /// quantified at all (`lost_ms` NaN), which fails safe to this tier because
    /// the abort-on-loss gate is refusing the same rip. Significant damage;
    /// consider a rescan or a different drive.
    Serious,
}

/// One output file a rip produced.
#[derive(Clone, Debug)]
pub struct RipFile {
    /// Absolute path written.
    pub path: std::path::PathBuf,
    /// Size in bytes.
    pub bytes: u64,
    /// Canonical title index this file came from.
    pub title_index: usize,
}

/// The result of a completed rip. Success, partial, and failure are all
/// expressed here rather than only through the `Result` — a partial rip that
/// wrote a usable MKV with some unreadable sectors is `Ok(Outcome { .. })` with
/// a non-`Clean` [`severity`](Outcome::severity), not an `Err`. The engine's
/// entry points do not build one; a front-end that wants it maps their results.
#[derive(Clone, Debug)]
pub struct Outcome {
    /// Files written (usually one per selected title).
    pub files: Vec<RipFile>,
    /// Total bytes the drive could never read. Units that could not be decrypted are not in it.
    pub unreadable_bytes: u64,
    /// Milliseconds of main-feature video affected by unreadable sectors.
    pub lost_ms: f64,
    /// Severity classification of the loss.
    pub severity: DamageSeverity,
    /// Wall-clock seconds the rip took.
    pub elapsed_secs: f64,
    /// Average throughput over the whole job, bytes/sec.
    pub avg_bps: u64,
}
