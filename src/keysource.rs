//! What the engine tells a key source about a disc.
//!
//! The engine looks up no key itself. An application gives it one or more [`KeySource`]s, each
//! over a file or a service, that return the disc's terminal **Unit Keys**. The trait and what
//! goes with it are those of `freemkv-keysources`, by the same names here.

use crate::aacs::types::Vid;
use crate::sector::SectorSource;
use std::any::Any;
use std::borrow::Cow;
use std::cell::RefCell;
use std::sync::Arc;

pub use freemkv_keysources::Error;
pub use freemkv_keysources::source::{
    DiscFile, Halt, KeySource, MIN_SAMPLE_UNITS, MatchedEntry, Miss, Progress, ResolveCtx,
    UnitKeyResolution,
};

/// The public AACS inputs a key source needs to look a disc up. Captured at
/// scan; carries no DERIVED secrets (no media key, VUK or plaintext unit key) —
/// only the disc identity and the on-disc AACS structures a source or key server
/// may key on. The on-disc structures are nonetheless key MATERIAL (the encrypted
/// title keys live in `unit_key_ro`), so [`Debug`] is hand-written and redacting;
/// see the impl below.
#[derive(Clone)]
pub struct DiscInputs {
    /// SHA-1 of `Unit_Key_RO.inf`, `0x`-prefixed hex. The value a keydb keys
    /// its per-disc entries by, and a key server identifies the disc with.
    pub disc_hash: String,
    /// Volume ID (16 bytes). `[0u8; 16]` when no authenticated handshake ran
    /// (e.g. an ISO/mapfile flow), which disables VID-keyed lookups.
    pub volume_id: [u8; 16],
    /// AACS major version (1 = V10 / BD AACS 1.0, 2 = V20+ / UHD). Drives the
    /// `Unit_Key_RO.inf` parse stride (48-byte V10 vs 64-byte V20/V21) when a
    /// keydb entry has a VUK to derive unit keys from. Defaults to 2.
    pub version: u8,
    /// Raw MKB bytes. Empty when not captured. Shared with the scanned
    /// [`crate::disc::AacsState`]: cloning `DiscInputs` never copies it.
    pub mkb: Arc<[u8]>,
    /// Raw `Unit_Key_RO.inf` bytes. Empty when not captured. Shared like `mkb`.
    pub unit_key_ro: Arc<[u8]>,
    /// Encrypted on-disc content sample units (each a 6144-byte aligned unit),
    /// for sources that validate a key server-side against real ciphertext
    /// (e.g. an online key service). Empty for sources that don't need them
    /// (a local keydb). Populated by the application — reading content requires
    /// the disc reader, which the library's scan does not retain — so
    /// [`crate::Disc::inputs`] leaves it empty for the caller to fill.
    pub samples: Vec<Vec<u8>>,
}

// Redacting Debug: a derived impl would print the Volume ID, the whole Unit_Key_RO.inf, the
// MKB and every ciphertext sample verbatim into a bug report's log.
impl std::fmt::Debug for DiscInputs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiscInputs")
            .field("disc_hash", &self.disc_hash)
            .field("volume_id", &"<redacted>")
            .field("version", &self.version)
            .field("mkb", &"<redacted>")
            .field("mkb_len", &self.mkb.len())
            .field("unit_key_ro", &"<redacted>")
            .field("unit_key_ro_len", &self.unit_key_ro.len())
            .field("samples", &"<redacted>")
            .field("samples_len", &self.samples.len())
            .finish()
    }
}

/// [`ResolveCtx`] over a scan-time [`DiscInputs`].
///
/// Pre-parses the encrypted title keys at construction (so `enc_title_keys` can
/// hand back a borrowed slice) at the version-appropriate `Unit_Key_RO.inf`
/// stride: [`DiscInputs::version`] is the disc's AACS major (1 → 48-byte V10 stride, else
/// 64-byte V20/V21 stride), matching the library resolver's dispatch.
pub struct DiscInputsCtx<'a> {
    inner: &'a DiscInputs,
    // The samples handed to sources: `inner.samples`, or a per-request set borrowed
    // from the resolver so a request never clones the inputs.
    samples: &'a [Vec<u8>],
    enc_keys: Cow<'a, [[u8; 16]]>,
    halt: Option<&'a crate::halt::Halt>,
    progress: Option<&'a crate::halt::Liveness>,
    // The disc and its capacity in sectors, for what is read only when a source asks for it.
    disc: Option<(RefCell<&'a mut dyn SectorSource>, u32)>,
    // Why `bdplus_files` failed: a source passes on only the text.
    fault: RefCell<Option<crate::error::Error>>,
}

/// The encrypted title keys of `inputs`, in on-disc order (see [`DiscInputsCtx::new`]).
pub(crate) fn parse_enc_title_keys(inputs: &DiscInputs) -> Vec<[u8; 16]> {
    use crate::aacs::inf::parse_title_keys;
    use crate::aacs::mkb::AacsVersion;
    if inputs.unit_key_ro.is_empty() {
        return Vec::new();
    }
    parse_title_keys(&inputs.unit_key_ro, AacsVersion::from_major(inputs.version))
        .map(|f| f.encrypted_keys.into_iter().map(|(_, k)| k).collect())
        .unwrap_or_else(|| {
            tracing::warn!("unit key file unparseable; no encrypted title keys");
            Vec::new()
        })
}

impl<'a> DiscInputsCtx<'a> {
    /// Build a context over `inputs`, parsing the encrypted title keys at the
    /// stride for the disc's own AACS major (`inputs.version`: 1 → 48-byte V10
    /// stride, else 64-byte V20/V21) — the single source of truth, no separate
    /// version argument to drift from it. An HD DVD `VTKF*.AACS` is detected by
    /// its magic ([`crate::aacs::inf::parse_title_keys`]).
    ///
    /// A malformed `unit_key_ro` parses to an empty key set rather than an error.
    pub fn new(inputs: &'a DiscInputs) -> Self {
        Self {
            inner: inputs,
            samples: &inputs.samples,
            enc_keys: Cow::Owned(parse_enc_title_keys(inputs)),
            halt: None,
            progress: None,
            disc: None,
            fault: RefCell::new(None),
        }
    }

    /// A context over `inputs` with `samples` in place of `inputs.samples` and the
    /// title keys already parsed by [`parse_enc_title_keys`]: nothing is copied or
    /// re-parsed per request.
    pub(crate) fn borrowed(
        inputs: &'a DiscInputs,
        samples: &'a [Vec<u8>],
        enc_keys: &'a [[u8; 16]],
    ) -> Self {
        Self {
            inner: inputs,
            samples,
            enc_keys: Cow::Borrowed(enc_keys),
            halt: None,
            progress: None,
            disc: None,
            fault: RefCell::new(None),
        }
    }

    /// The ctx the `keys` module hands every source (§2.12): `halt` and `progress`
    /// come back from [`ResolveCtx::halt`] and [`ResolveCtx::progress`].
    pub(crate) fn with_stop(
        self,
        halt: Option<&'a crate::halt::Halt>,
        progress: Option<&'a crate::halt::Liveness>,
    ) -> Self {
        Self {
            halt,
            progress,
            ..self
        }
    }

    // The engine's own error of the last failed read, where `e` is a source's word for it.
    pub(crate) fn error_of(&self, e: Error) -> crate::error::Error {
        match self.fault.take() {
            Some(fault) if matches!(e, Error::DiscRead { .. }) => fault,
            _ => e.into(),
        }
    }

    // With the disc itself, `capacity` sectors long, to read from while a source is asked.
    pub(crate) fn with_disc(self, reader: &'a mut dyn SectorSource, capacity: u32) -> Self {
        Self {
            disc: Some((RefCell::new(reader), capacity)),
            ..self
        }
    }
}

impl ResolveCtx for DiscInputsCtx<'_> {
    fn disc_hash(&self) -> &str {
        &self.inner.disc_hash
    }
    fn vid(&self) -> Option<Vid> {
        if self.inner.volume_id == [0u8; 16] {
            None
        } else {
            Some(Vid(self.inner.volume_id))
        }
    }
    fn mkb(&self) -> &[u8] {
        &self.inner.mkb
    }
    fn enc_title_keys(&self) -> &[[u8; 16]] {
        &self.enc_keys
    }
    fn samples(&self, n: usize) -> Vec<Vec<u8>> {
        self.samples.iter().take(n).cloned().collect()
    }
    fn unit_key_ro(&self) -> &[u8] {
        &self.inner.unit_key_ro
    }
    fn bdplus_files(&self) -> Result<Vec<DiscFile>, Error> {
        let Some((reader, capacity)) = &self.disc else {
            return Ok(Vec::new());
        };
        crate::keys::bdplus::files(&mut **reader.borrow_mut(), *capacity).map_err(|e| {
            if matches!(e, crate::error::Error::Halted) {
                return Error::Halted;
            }
            let reason = e.to_string();
            self.fault.replace(Some(e));
            Error::DiscRead { reason }
        })
    }
    fn halt(&self) -> Option<&Halt> {
        self.halt.map(crate::halt::Halt::as_arc)
    }
    fn progress(&self) -> Option<Arc<dyn Progress>> {
        let alive = self.progress?.clone();
        Some(Arc::new(Alive(alive)))
    }
}

// The op's [`Liveness`](crate::halt::Liveness) as a source sees it.
struct Alive(crate::halt::Liveness);

impl Progress for Alive {
    fn bump(&self) {
        self.0.bump();
    }
    fn busy(&self) -> Box<dyn Any> {
        Box::new(self.0.busy())
    }
}

/// Read up to `n` ENCRYPTED 6144-byte aligned units from `title`'s body, raw (no decrypt):
/// the samples for [`DiscInputs::samples`]. "Encrypted" is the container's own flag: the
/// AACS CPI (`buf[0] & 0xc0`) for BD-TS, any pack flagged scrambled for a program stream
/// (HD DVD), never a look at the TS sync.
///
/// A Stop, a lost drive or a transport failure ends sampling with the units read so far and
/// no error. A short or empty result is not proof of clear content: check your `Halt` and
/// the drive.
pub fn read_encrypted_units(
    reader: &mut dyn SectorSource,
    title: &crate::disc::DiscTitle,
    n: usize,
) -> Vec<Vec<u8>> {
    let format = title.content_format;
    let flagged = |u: &[u8]| crate::aacs::content::aacs_unit_encrypted(u, format);
    let starts = crate::keys::evidence::clip_starts(&title.clips);
    let clips = crate::keys::evidence::by_clip(&title.extents, &starts);
    encrypted_units_until(reader, &clips, format, n, &[], None, &flagged)
}

// Up to `n` units of `clips` (each clip's extents) that `wanted` accepts, none touching a `skip`
// range `[start, end)`, sorted and disjoint (FMTS segments: their units carry a forensic key).
// A Stop on `halt` ends it before the next read, with what it has.
pub(crate) fn encrypted_units_until(
    reader: &mut dyn SectorSource,
    clips: &[&[crate::disc::Extent]],
    format: crate::disc::ContentFormat,
    n: usize,
    skip: &[(u32, u32)],
    halt: Option<&crate::halt::Halt>,
    wanted: &dyn Fn(&[u8]) -> bool,
) -> Vec<Vec<u8>> {
    use crate::aacs::content::{ALIGNED_UNIT_LEN, ALIGNED_UNIT_SECTORS};
    const CHUNK_UNITS: u32 = 15; // 45 sectors/read — under the drive transfer cap
    // Several evenly spaced points across EACH extent, not the midpoint onward: a title that
    // starts late or lands in a clear stretch must still yield samples. Without any, key
    // acquisition probes every stream file instead.
    const PROBES_PER_EXTENT: u32 = 8;
    // Reads that succeed with no wanted unit, from the start, before each further extent gets
    // one probe.
    const THIN_AFTER: u32 = 64;

    let mut out: Vec<Vec<u8>> = Vec::new();
    if n == 0 {
        return out;
    }
    let mut barren = 0u32;
    for extents in clips {
        let mut offset = 0u64;
        for ext in *extents {
            // A clip's BD units run on across its extents (KS-1, KS-2): start at the first one that
            // begins in this extent.
            let lead = match format {
                crate::disc::ContentFormat::BdTs => {
                    offset.next_multiple_of(ALIGNED_UNIT_SECTORS as u64) - offset
                }
                _ => 0,
            } as u32;
            offset += ext.sector_count as u64;
            let start_lba = ext.start_lba.saturating_add(lead);
            let total_units = ext.sector_count.saturating_sub(lead) / ALIGNED_UNIT_SECTORS;
            if total_units == 0 {
                continue;
            }
            let probes = if out.is_empty() && barren >= THIN_AFTER {
                1
            } else {
                PROBES_PER_EXTENT
            };
            // First unit not yet covered by an earlier probe: on a small extent the
            // probe windows overlap, and a re-read unit would be a duplicate sample.
            let mut next_unit = 0u32;
            for p in 1..=probes {
                // Probe at p/(P+1) of the extent: spreads P points across it while
                // skipping the clear nav at the very head.
                let probe = ((total_units as u64 * p as u64) / (u64::from(probes) + 1)) as u32;
                let unit = probe.max(next_unit);
                if unit >= total_units {
                    continue;
                }
                let units_this = CHUNK_UNITS.min(total_units - unit);
                next_unit = unit + units_this;
                // Saturate: start_lba comes from attacker-controlled UDF/MPLS extents;
                // near u32::MAX it would otherwise panic (debug) or wrap (release).
                // An over-capacity LBA fails as a read error, handled below.
                let lba = start_lba.saturating_add(unit.saturating_mul(ALIGNED_UNIT_SECTORS));
                let count = (units_this * ALIGNED_UNIT_SECTORS) as u16;
                if halt.is_some_and(|h| h.is_cancelled()) {
                    return out;
                }
                let mut buf = vec![0u8; count as usize * 2048];
                // `false` = no recovery retries; reader is the raw drive/file (no
                // decrypt decorator). A read error skips only THAT probe — it must not
                // abandon the rest of the extent (the old `break` blinded the sampler).
                match reader.read_sectors(lba, count, &mut buf, false) {
                    Ok(_) => {}
                    // A Stop, a dead bus or a gone source is not a bad probe: every remaining one
                    // would only re-hit the drive.
                    Err(e) if crate::keys::evidence::fatal_read_of(reader, &e) => return out,
                    Err(_) => continue,
                }
                for i in 0..units_this as usize {
                    let o = i * ALIGNED_UNIT_LEN;
                    if o + ALIGNED_UNIT_LEN > buf.len() {
                        break;
                    }
                    let u = &buf[o..o + ALIGNED_UNIT_LEN];
                    let at = lba as u64 + (i as u64) * ALIGNED_UNIT_SECTORS as u64;
                    let skipped = u32::try_from(at).is_ok_and(|s| {
                        crate::keys::overlaps(skip, s, s.saturating_add(ALIGNED_UNIT_SECTORS))
                    });
                    if skipped {
                        continue;
                    }
                    if wanted(u) {
                        out.push(u.to_vec());
                        if out.len() >= n {
                            return out;
                        }
                    }
                }
                if out.is_empty() {
                    barren += 1;
                }
            }
        }
    }
    out
}

#[cfg(test)]
#[path = "keysource_tests.rs"]
mod tests;
