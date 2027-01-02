//! Test fixtures for the keys-up-front (KU) engine tests: a scannable AACS-encrypted BD
//! image (one playlist per stream file) and counting fake key sources.
//!
//! The MPLS/CLPI builders follow libfreemkv's crate-private test builders. Each clip is
//! BD LPCM audio in real TS/PES, so a title muxes to a verifiable MKV.

use libfreemkv::aacs::mkb::AacsVersion;
use libfreemkv::aacs::types::UnitKey;
use libfreemkv::disc::ContentSegment;
use libfreemkv::keysource::ResolveCtx;
use libfreemkv::test_util::{BdFile, EncryptedBdImage, MemSource, encrypted_bd_image};
use libfreemkv::{Disc, KeySource, KeySourceFactory, SectorSource};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::SubscriberExt as _;

#[path = "../tests/common/disc.rs"]
mod disc;
pub(crate) use disc::blank_disc;
#[path = "../tests/common/fn_reader.rs"]
mod fn_reader;
pub(crate) use fn_reader::{FnReader, fn_reader};

pub(crate) const K1: [u8; 16] = *b"\xA1KU-E1 key one!!";
pub(crate) const K2: [u8; 16] = *b"\xB2KU-E1 key two!!";
pub(crate) const VID: [u8; 16] = *b"\x5AKU-E1 volumeID!";

/// Units per clip: at least `MIN_SAMPLE_UNITS` (8) encrypted units, so a
/// sample-dependent source is asked with this piece alone (KU §2.3 step 9.2).
pub(crate) const CLIP_UNITS: u32 = 10;

/// The clips' one elementary stream: BD LPCM stereo 48 kHz 16-bit on this PID.
pub(crate) const AUDIO_PID: u16 = 0x1100;
/// Each title's running time; its clip's audio spans it.
pub(crate) const TITLE_SECS: u32 = 120;

// A one-PlayItem MPLS on `clip` whose STN lists the LPCM stream (KS-10 aside, one CPS
// unit per clip here). In/out times in 45 kHz ticks from 1 s.
fn one_item_mpls(clip: &[u8; 5]) -> Vec<u8> {
    mpls(&[(*clip, TITLE_SECS)], b"eng")
}

// A sequential MPLS playing `items` in order, `(clip, seconds)` each from 1 s into the clip;
// the first item's STN lists the LPCM stream in `language`, a later item's lists nothing.
fn mpls(items: &[([u8; 5], u32)], language: &[u8; 3]) -> Vec<u8> {
    let mut pl = vec![0u8; 6];
    pl.extend_from_slice(&(items.len() as u16).to_be_bytes());
    pl.extend_from_slice(&[0u8; 2]);
    for (i, (clip, secs)) in items.iter().enumerate() {
        let mut item = clip.to_vec();
        item.extend_from_slice(b"M2TS");
        item.extend_from_slice(&[0u8; 3]);
        item.extend_from_slice(&45_000u32.to_be_bytes());
        item.extend_from_slice(&(45_000u32 * (1 + secs)).to_be_bytes());
        item.extend_from_slice(&[0u8; 12]);
        let audio = u8::from(i == 0);
        let mut stn = vec![0u8, 0, 0, 0, 0, audio, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        if i == 0 {
            stn.extend_from_slice(&[3, 0x01]);
            stn.extend_from_slice(&AUDIO_PID.to_be_bytes());
            stn.extend_from_slice(&[5, 0x80, 0x31]);
            stn.extend_from_slice(language);
        }
        item.extend_from_slice(&stn);
        pl.extend_from_slice(&(item.len() as u16).to_be_bytes());
        pl.extend_from_slice(&item);
    }
    let pl_len = (pl.len() - 4) as u32;
    pl[0..4].copy_from_slice(&pl_len.to_be_bytes());
    let mut buf = b"MPLS0200".to_vec();
    buf.extend_from_slice(&58u32.to_be_bytes());
    buf.extend_from_slice(&[0u8; 28]);
    // AppInfoPlayList: length 14, reserved, PlayList_playback_type 1 (sequential), as real
    // discs declare, so the scan describes each title by segments.
    buf.extend_from_slice(&14u32.to_be_bytes());
    buf.extend_from_slice(&[0, 1]);
    buf.extend_from_slice(&[0u8; 12]);
    buf.extend_from_slice(&pl);
    buf
}

// Source packet `k` of a clip: a TP_extra_header (CPI 11₂ when `encrypted`, KS-5) and one
// TS packet holding one whole LPCM PES (private_stream_1), PTS spread over the title.
fn lpcm_source_packet(k: u32, n: u32, encrypted: bool) -> [u8; 192] {
    const AUDIO: usize = 160;
    let mut p = [0u8; 192];
    p[..4].copy_from_slice(&(k * 100).to_be_bytes());
    p[0] = if encrypted { p[0] | 0xC0 } else { p[0] & 0x3F };
    let ts = &mut p[4..];
    ts[..4].copy_from_slice(&[0x47, 0x40 | (AUDIO_PID >> 8) as u8, AUDIO_PID as u8, 0x30]);
    ts[3] |= (k & 0x0F) as u8;
    let stuffing = 188 - 4 - 1 - (14 + 4 + AUDIO);
    ts[4] = stuffing as u8;
    ts[5] = 0x00;
    ts[6..5 + stuffing].fill(0xFF);
    let pts = 90_000u64 + u64::from(k) * 90_000 * u64::from(TITLE_SECS) / u64::from(n);
    let pes = &mut ts[5 + stuffing..];
    pes[..4].copy_from_slice(&[0, 0, 1, 0xBD]);
    pes[4..6].copy_from_slice(&((8 + 4 + AUDIO) as u16).to_be_bytes());
    pes[6..9].copy_from_slice(&[0x81, 0x80, 5]);
    pes[9] = 0x21 | ((pts >> 29) & 0x0E) as u8;
    pes[10..12].copy_from_slice(&((((pts >> 14) & 0xFFFE) | 1) as u16).to_be_bytes());
    pes[12..14].copy_from_slice(&((((pts << 1) & 0xFFFE) | 1) as u16).to_be_bytes());
    pes[14..16].copy_from_slice(&(AUDIO as u16).to_be_bytes());
    pes[16] = 0x31;
    pes[17] = 0x40;
    for (i, b) in pes[18..18 + AUDIO].iter_mut().enumerate() {
        *b = (k as usize * 7 + i) as u8;
    }
    p
}

// A CLPI with what `clpi::parse` needs: magic and the source packet count at 56.
fn minimal_clpi(source_packets: u32) -> Vec<u8> {
    let mut d = vec![0u8; 60];
    d[0..4].copy_from_slice(b"HDMV");
    d[4..8].copy_from_slice(b"0200");
    d[56..60].copy_from_slice(&source_packets.to_be_bytes());
    d
}

/// A scanned fixture: the image a drive would serve, the disc its scan found, and the
/// sectors holding its playlists and `Unit_Key_RO.inf`.
pub(crate) struct Fx {
    pub img: EncryptedBdImage,
    pub disc: Disc,
    /// `(start, sectors)` of every MPLS and of `/AACS/Unit_Key_RO.inf`.
    pub metadata: Vec<(u32, u32)>,
}

impl Fx {
    pub(crate) fn source(&self) -> MemSource {
        MemSource::new(self.img.image.clone())
    }

    /// Write the image to `dir/name` and return its path.
    pub(crate) fn write(&self, dir: &Path, name: &str) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, &self.img.image).unwrap();
        p
    }

    /// The image as a disc folder under `root` (`AACS/` + `BDMV/`); returns clip 0's path.
    pub(crate) fn write_folder(&self, root: &Path) -> PathBuf {
        let n = self.disc.titles.len();
        let mut names = vec!["BDMV/index.bdmv".to_string()];
        for (dir, ext) in [
            ("PLAYLIST", "mpls"),
            ("CLIPINF", "clpi"),
            ("STREAM", "m2ts"),
        ] {
            names.extend((0..n).map(|i| format!("BDMV/{dir}/{i:05}.{ext}")));
        }
        let uk_ro = ("AACS/Unit_Key_RO.inf".to_string(), uk_ro_extent(&self.img));
        let files = names.into_iter().zip(self.img.files.iter().copied());
        for (rel, (start, sectors)) in files.chain([uk_ro]) {
            let (a, len) = (start as usize * 2048, sectors as usize * 2048);
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, &self.img.image[a..a + len]).unwrap();
        }
        root.join("BDMV/STREAM/00000.m2ts")
    }

    /// `(start, sectors)` of stream file `i` (clip `i`).
    pub(crate) fn clip(&self, i: usize) -> (u32, u32) {
        self.img.files[self.img.files.len() - self.disc.titles.len() + i]
    }
}

/// A BD image with one title per entry of `clips` (each `CLIP_UNITS` units encrypted with
/// its key, `None` = clear), declaring `declared` CPS units. Scanned like a real image.
pub(crate) fn bd_image(clips: &[Option<[u8; 16]>], declared: usize) -> Fx {
    let sized: Vec<(Option<[u8; 16]>, u32)> = clips.iter().map(|k| (*k, CLIP_UNITS)).collect();
    bd_image_sized(&sized, declared)
}

/// [`bd_image`] with a duplicated UDF metadata mirror appended, rescanned.
pub(crate) fn mirrored_bd_image(
    clips: &[Option<[u8; 16]>],
    declared: usize,
) -> (Fx, libfreemkv::test_util::MetadataMirrorLayout) {
    let mut fx = bd_image(clips, declared);
    let layout = libfreemkv::test_util::add_metadata_mirror(&mut fx.img);
    let mut src = fx.source();
    let cap = src.capacity_sectors();
    fx.disc = Disc::scan_image(&mut src, cap, &libfreemkv::ScanOptions::default()).unwrap();
    (fx, layout)
}

/// [`bd_image`] with each clip's length in units (a larger title's piece is asked first).
pub(crate) fn bd_image_sized(sized: &[(Option<[u8; 16]>, u32)], declared: usize) -> Fx {
    let playlists = (0..sized.len())
        .map(|i| one_item_mpls(&clip_id(i)))
        .collect();
    bd_image_playlists(sized, declared, playlists)
}

/// Two cuts of one programme, a branch variant: title 0 the English cut (clip 0, then 10 s of
/// clip 1), title 1 the German cut (clip 0, then 5 s of the smaller clip 2). Clips 0 and 1
/// are keyed K1, clip 2 K2.
pub(crate) fn branch_image() -> Fx {
    let sized = [
        (Some(K1), CLIP_UNITS),
        (Some(K1), CLIP_UNITS),
        (Some(K2), 8),
    ];
    let english = mpls(&[(clip_id(0), TITLE_SECS), (clip_id(1), 10)], b"eng");
    let german = mpls(&[(clip_id(0), TITLE_SECS), (clip_id(2), 5)], b"deu");
    bd_image_playlists(&sized, 2, vec![english, german])
}

fn clip_id(i: usize) -> [u8; 5] {
    format!("{i:05}").as_bytes().try_into().unwrap()
}

// A BD image of the clips `sized` (as [`bd_image_sized`]) whose playlists are `playlists`,
// one title each.
fn bd_image_playlists(
    sized: &[(Option<[u8; 16]>, u32)],
    declared: usize,
    playlists: Vec<Vec<u8>>,
) -> Fx {
    let clips: Vec<Option<[u8; 16]>> = sized.iter().map(|c| c.0).collect();
    let uk_ro = libfreemkv::test_util::unit_key_ro(
        AacsVersion::V10,
        &vec![[0xEE; 16]; declared],
        &vec![1u16; clips.len()],
    );
    let (n, p) = (clips.len(), playlists.len());
    let mut files = vec![BdFile::new("BDMV/index.bdmv", 1, None)];
    for i in 0..p {
        files.push(BdFile::new(format!("BDMV/PLAYLIST/{i:05}.mpls"), 1, None));
    }
    for i in 0..n {
        files.push(BdFile::new(format!("BDMV/CLIPINF/{i:05}.clpi"), 1, None));
    }
    for (i, key) in clips.iter().enumerate() {
        files.push(BdFile::new(
            format!("BDMV/STREAM/{i:05}.m2ts"),
            sized[i].1 * 3,
            *key,
        ));
    }
    let mut img = encrypted_bd_image(&files, &uk_ro);
    for (i, key) in clips.iter().enumerate() {
        let (start, _) = img.files[1 + p + n + i];
        let n_packets = sized[i].1 * 32;
        for u in 0..sized[i].1 {
            let mut unit: Vec<u8> = (0..32)
                .flat_map(|j| lpcm_source_packet(u * 32 + j, n_packets, key.is_some()))
                .collect();
            let at = (start + u * 3) as usize * 2048;
            img.plain[at..at + unit.len()].copy_from_slice(&unit);
            if let Some(k) = key {
                assert!(libfreemkv::aacs::content::encrypt_unit(&mut unit, k));
            }
            img.image[at..at + unit.len()].copy_from_slice(&unit);
        }
    }
    let clpis = sized
        .iter()
        .enumerate()
        .map(|(i, &(_, units))| (1 + p + i, minimal_clpi(units * 32)));
    let mpls = playlists
        .into_iter()
        .enumerate()
        .map(|(i, bytes)| (1 + i, bytes));
    for (f, bytes) in mpls.chain(clpis) {
        let at = img.files[f].0 as usize * 2048;
        img.image[at..at + bytes.len()].copy_from_slice(&bytes);
    }
    let mut src = MemSource::new(img.image.clone());
    let cap = src.capacity_sectors();
    let disc = Disc::scan_image(&mut src, cap, &libfreemkv::ScanOptions::default()).unwrap();
    assert_eq!(
        disc.titles.len(),
        p,
        "the fixture scans to one title per playlist"
    );
    let mut metadata: Vec<(u32, u32)> = img.files[1..=p].to_vec();
    metadata.push(uk_ro_extent(&img));
    Fx {
        img,
        disc,
        metadata,
    }
}

// The one extent of `/AACS/Unit_Key_RO.inf` in the image.
fn uk_ro_extent(img: &EncryptedBdImage) -> (u32, u32) {
    let mut src = MemSource::new(img.image.clone());
    let fs = libfreemkv::read_filesystem(&mut src).unwrap();
    fs.file_extents(&mut src, "/AACS/Unit_Key_RO.inf").unwrap()[0]
}

/// One request a fake source answered.
#[derive(Clone, Debug)]
pub(crate) struct Call {
    pub who: &'static str,
    pub vid: Option<[u8; 16]>,
    /// A forensic (FMTS index-key) request (KU §5.1).
    pub forensic: bool,
}

/// Every request the fakes of one factory answered, shared across its builds.
#[derive(Clone, Default)]
pub(crate) struct Calls(pub Arc<Mutex<Vec<Call>>>);

impl Calls {
    pub(crate) fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }
    pub(crate) fn all(&self) -> Vec<Call> {
        self.0.lock().unwrap().clone()
    }
    pub(crate) fn forensic(&self) -> usize {
        self.all().iter().filter(|c| c.forensic).count()
    }
    /// The requests `who` answered: `"keydb"` or `"online"`.
    pub(crate) fn by(&self, who: &str) -> usize {
        self.all().iter().filter(|c| c.who == who).count()
    }
}

/// How a fake answers.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Answer {
    /// A keydb: every held key, asked once per resolve (sample-independent).
    Keydb,
    /// An online service: the held key that opens the samples, asked per piece.
    Online,
    /// An online service that can derive the key only with the disc's VID (KS-16).
    OnlineNeedsVid,
    /// A keydb that matched the disc and holds its Media Key but got no VID: no key, the
    /// "matched > no VID" miss path (KU J23: a Km path, so the VID would help).
    KeydbKmNoVid,
    /// An online service that answers with a failure (a 5xx): E7028, not transport class.
    Unavailable,
    /// An online service that never answers (transport class: `resolve` retries it, J13).
    Down,
    /// A keydb that answers its first request, then fails to read (E8002, `KeydbInvalid`).
    KeydbThenUnreadable,
}

impl Answer {
    fn is_online(self) -> bool {
        !matches!(
            self,
            Answer::Keydb | Answer::KeydbKmNoVid | Answer::KeydbThenUnreadable
        )
    }
}

struct Fake {
    who: &'static str,
    answer: Answer,
    keys: Vec<[u8; 16]>,
    fmts: Vec<[u8; 16]>,
    calls: Calls,
    // Unit-key requests this spec's fakes answered, across every build of the factory.
    asked: Arc<AtomicUsize>,
}

// Whether `key` opens `unit`: every decrypted source packet has TS sync (KS-2).
fn opens(unit: &[u8], key: &[u8; 16]) -> bool {
    let mut u = unit.to_vec();
    libfreemkv::test_util::decrypt_unit(&mut u, key);
    u.chunks(192).all(|p| p[4] == 0x47)
}

impl Fake {
    // The fake's one answer, shared by both of its lookups.
    fn answer_for(&self, ctx: &dyn ResolveCtx) -> libfreemkv::Result<Vec<UnitKey>> {
        let vid = ctx.vid().map(|v| v.0);
        self.calls.0.lock().unwrap().push(Call {
            who: self.who,
            vid,
            forensic: false,
        });
        if matches!(self.answer, Answer::Unavailable | Answer::Down) {
            return Err(libfreemkv::Error::KeyServiceUnavailable);
        }
        let asked_before = self.asked.fetch_add(1, Ordering::SeqCst) > 0;
        if self.answer == Answer::KeydbThenUnreadable && asked_before {
            return Err(libfreemkv::Error::KeydbInvalid);
        }
        let keys: Vec<[u8; 16]> = match self.answer {
            Answer::Keydb | Answer::Unavailable | Answer::Down | Answer::KeydbThenUnreadable => {
                self.keys.clone()
            }
            Answer::KeydbKmNoVid => Vec::new(),
            Answer::OnlineNeedsVid if vid.is_none() => Vec::new(),
            Answer::Online | Answer::OnlineNeedsVid => {
                let samples = ctx.samples(usize::MAX).unwrap_or_default();
                let first = samples.first().cloned().unwrap_or_default();
                self.keys
                    .iter()
                    .filter(|k| first.len() == 6144 && opens(&first, k))
                    .copied()
                    .collect()
            }
        };
        Ok(keys
            .into_iter()
            .enumerate()
            .map(|(i, k)| UnitKey::new(i as u32, k))
            .collect())
    }
}

impl KeySource for Fake {
    fn get_unit_keys(&self, ctx: &dyn ResolveCtx) -> libfreemkv::Result<Vec<UnitKey>> {
        self.answer_for(ctx)
    }
    fn get_fmts_indexes(&self, ctx: &dyn ResolveCtx) -> libfreemkv::Result<Vec<UnitKey>> {
        let call = Call {
            who: self.who,
            vid: ctx.vid().map(|v| v.0),
            forensic: true,
        };
        self.calls.0.lock().unwrap().push(call);
        Ok(self
            .fmts
            .iter()
            .enumerate()
            .map(|(i, k)| UnitKey::new(i as u32, *k))
            .collect())
    }
    fn label(&self) -> &'static str {
        self.who
    }
    fn resolve_unit_keys(
        &self,
        ctx: &dyn ResolveCtx,
    ) -> libfreemkv::Result<libfreemkv::keysource::UnitKeyResolution> {
        let keys = self.answer_for(ctx)?;
        let km_no_vid = self.answer == Answer::KeydbKmNoVid;
        Ok(libfreemkv::keysource::UnitKeyResolution {
            keys,
            matched: km_no_vid,
            miss_path: if km_no_vid {
                vec![libfreemkv::aacs::trace::KeyNode::NoVid]
            } else {
                Vec::new()
            },
            ..Default::default()
        })
    }
    fn last_failure_was_transport(&self) -> bool {
        self.answer == Answer::Down
    }
    fn answer_depends_on_samples(&self) -> bool {
        self.answer.is_online()
    }
    fn uses_vid(&self) -> bool {
        self.answer.is_online()
    }
}

/// A factory building one fake per `(answer, keys)`, recording into `calls`. The
/// returned `Arc` also counts the factory's own holders (LK7: nothing may keep it).
pub(crate) fn factory(specs: &[(Answer, &[[u8; 16]])], calls: &Calls) -> KeySourceFactory {
    fmts_factory(specs, &[], calls)
}

/// [`factory`] whose sources also answer the forensic index keys `fmts` (KU §5.2).
pub(crate) fn fmts_factory(
    specs: &[(Answer, &[[u8; 16]])],
    fmts: &[[u8; 16]],
    calls: &Calls,
) -> KeySourceFactory {
    let specs: Vec<(Answer, Vec<[u8; 16]>, Arc<AtomicUsize>)> = specs
        .iter()
        .map(|(a, k)| (*a, k.to_vec(), Arc::default()))
        .collect();
    let (fmts, calls) = (fmts.to_vec(), calls.clone());
    Arc::new(move || {
        specs
            .iter()
            .map(|(answer, keys, asked)| {
                Box::new(Fake {
                    who: if answer.is_online() {
                        "online"
                    } else {
                        "keydb"
                    },
                    answer: *answer,
                    keys: keys.clone(),
                    fmts: fmts.clone(),
                    calls: calls.clone(),
                    asked: asked.clone(),
                }) as Box<dyn KeySource>
            })
            .collect()
    })
}

/// Resolve `scope` over `fx` from `specs`, the way a rip's up-front resolve does.
pub(crate) fn resolve(
    fx: &Fx,
    scope: libfreemkv::keys::KeyScope,
    specs: &[(Answer, &[[u8; 16]])],
    calls: &Calls,
) -> libfreemkv::Result<libfreemkv::keys::KeyRing> {
    acquire(fx, &mut fx.source(), scope, &factory(specs, calls))
}

/// The keys `sources` give for `scope` of the disc of `fx`, read by `drive`.
pub(crate) fn acquire(
    fx: &Fx,
    drive: &mut dyn SectorSource,
    scope: libfreemkv::keys::KeyScope,
    sources: &KeySourceFactory,
) -> libfreemkv::Result<libfreemkv::keys::KeyRing> {
    libfreemkv::keys::KeyRing::acquire_for_disc(
        &fx.disc,
        drive,
        scope,
        sources,
        libfreemkv::keys::AcquireOptions::default(),
        &libfreemkv::Ctx::default(),
    )
    .map(|r| r.keys)
}

/// A front end that asks to stop whenever the closure says so.
pub(crate) struct StopWhen<F>(pub F);

impl<F: Fn() -> bool + Send + Sync> crate::Sink for StopWhen<F> {
    fn should_cancel(&self) -> bool {
        (self.0)()
    }
}

#[derive(Clone, Default)]
struct LogBuf(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogBuf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The text `f` logs on this thread.
pub(crate) fn logged(f: impl FnOnce()) -> String {
    logged_at(LevelFilter::TRACE, f)
}

/// The text `f` logs on this thread at `level` or above.
pub(crate) fn logged_at(level: LevelFilter, f: impl FnOnce()) -> String {
    // A second live dispatcher keeps a callsite's interest from being cached as `never` by a
    // parallel test that has no subscriber.
    let _second = tracing::Dispatch::new(tracing_subscriber::registry());
    let buf = LogBuf::default();
    let sink = buf.clone();
    let layer = tracing_subscriber::fmt::layer()
        .with_writer(move || sink.clone())
        .with_ansi(false);
    let subscriber = tracing_subscriber::registry().with(level).with(layer);
    tracing::subscriber::with_default(subscriber, f);
    let bytes = buf.0.lock().unwrap().clone();
    String::from_utf8(bytes).unwrap()
}

/// What a fake drive refuses (media damage), switchable between phases of a test.
#[derive(Clone, Copy)]
pub(crate) enum Damage {
    None,
    /// Every read touching `[s, e)`.
    Range(u32, u32),
    /// Every read touching `[s, e)` except one wholly inside `[ok_s, ok_e)`.
    RangeExcept(u32, u32, u32, u32),
    /// Every read of 9+ sectors touching `[s, e)`: the on-arrival side reads (up to 32
    /// units), never a pass's own read of one widened unit (KU §2.4).
    LongReads(u32, u32),
    /// Every read touching `[s, e)` fails as a dead bus (a transport fault).
    Transport(u32, u32),
}

/// A random-access fake drive over an image, with switchable [`Damage`].
#[derive(Clone)]
pub(crate) struct Drive {
    inner: MemSource,
    damage: Arc<Mutex<Damage>>,
}

impl Drive {
    pub(crate) fn new(image: &[u8]) -> Self {
        Drive {
            inner: MemSource::new(image.to_vec()),
            damage: Arc::new(Mutex::new(Damage::None)),
        }
    }
    pub(crate) fn set(&self, d: Damage) {
        *self.damage.lock().unwrap() = d;
    }
}

impl SectorSource for Drive {
    fn capacity_sectors(&self) -> u32 {
        self.inner.capacity_sectors()
    }
    fn read_sectors(
        &mut self,
        lba: u32,
        count: u16,
        buf: &mut [u8],
        r: bool,
    ) -> libfreemkv::Result<usize> {
        let end = lba + count as u32;
        let touches = |s: u32, e: u32| s < end && lba < e;
        let dead = match *self.damage.lock().unwrap() {
            Damage::None => false,
            Damage::Range(s, e) => touches(s, e),
            Damage::RangeExcept(s, e, os, oe) => touches(s, e) && !(os <= lba && end <= oe),
            Damage::LongReads(s, e) => count >= 9 && touches(s, e),
            Damage::Transport(s, e) => {
                if touches(s, e) {
                    return Err(libfreemkv::Error::DiscRead {
                        sector: lba as u64,
                        status: Some(libfreemkv::scsi::SCSI_STATUS_TRANSPORT_FAILURE),
                        sense: None,
                    });
                }
                false
            }
        };
        if dead {
            return Err(libfreemkv::Error::DiscRead {
                sector: lba as u64,
                status: None,
                sense: None,
            });
        }
        self.inner.read_sectors(lba, count, buf, r)
    }
}

pub(crate) const F1: [u8; 16] = *b"\xE5KU-E1 forensic1";
pub(crate) const F2: [u8; 16] = *b"\xF6KU-E1 forensic2";
const ALT: [u8; 16] = *b"\x07KU-E1 alternate";

/// An AACS 2.1 FMTS disc (KS-25, KS-26: evidence, no public spec), after libfreemkv's
/// KU-L2 fixture: clip 0 (K1, 10 units), forensic clip 1 (base K2, 60 units) with an
/// index-1 segment over units 0..16 and an index-2 one over 20..36. Our phase is Even
/// (F1 / F2); odd segment units are the alternate variant, except that with `verify` index
/// 2's odd units also open with F2, so only `Phase::Verify` decrypts them (KU §5.3).
/// Titles: [0], [1], [0, 1].
pub(crate) fn fmts_image_with(verify: bool) -> Fx {
    fmts_image_of(&[(1, 0, 16), (2, 20, 36)], verify)
}

/// An FMTS disc whose one segment, index 1 over units 40..56, lies behind the units that prove
/// K2: a drive that cannot read the segment table still keys the clip.
pub(crate) fn late_fmts_image() -> Fx {
    fmts_image_of(&[(1, 40, 56)], false)
}

// [`fmts_image_with`] over `segs`: (index, first unit, end unit).
fn fmts_image_of(segs: &[(u16, u32, u32)], verify: bool) -> Fx {
    let files = [
        BdFile::new("BDMV/STREAM/00001.m2ts", 30, Some(K1)),
        BdFile::new("BDMV/STREAM/00002.fmts", 180, Some(K2)),
        BdFile::new("AACS/IndividualSegment.tbl", 1, None),
    ];
    let uk_ro = libfreemkv::test_util::unit_key_ro(AacsVersion::V10, &[[0xEE; 16]; 2], &[1; 3]);
    let mut img = encrypted_bd_image(&files, &uk_ro);
    let mut tbl = Vec::new();
    tbl.extend_from_slice(&0x0100_0000u32.to_be_bytes());
    tbl.extend_from_slice(&(segs.len() as u16).to_be_bytes());
    tbl.extend_from_slice(&16u16.to_be_bytes());
    for &(index, a, b) in segs {
        tbl.extend_from_slice(&0x0100_0000u32.to_be_bytes());
        tbl.extend_from_slice(&index.to_be_bytes());
        tbl.extend_from_slice(&1u16.to_be_bytes());
        tbl.extend_from_slice(&(a * 32).to_be_bytes());
        tbl.extend_from_slice(&(b * 32 - 1).to_be_bytes());
    }
    let at = img.files[2].0 as usize * 2048;
    img.image[at..at + tbl.len()].copy_from_slice(&tbl);
    let clip = img.files[1].0;
    for &(index, a, b) in segs {
        let ours = if index == 1 { F1 } else { F2 };
        for u in a..b {
            let alt = if verify && index == 2 { ours } else { ALT };
            let key = if (u - a) % 2 == 0 { ours } else { alt };
            let at = (clip + u * 3) as usize * 2048;
            let mut unit = img.plain[at..at + 6144].to_vec();
            assert!(libfreemkv::aacs::content::encrypt_unit(&mut unit, &key));
            img.image[at..at + 6144].copy_from_slice(&unit);
        }
    }
    let disc = manual_disc(&img, &uk_ro, &[&[0], &[1], &[0, 1]]);
    Fx {
        img,
        disc,
        metadata: Vec::new(),
    }
}

/// [`fmts_image_with`] without the `Phase::Verify` variant.
pub(crate) fn fmts_image() -> Fx {
    fmts_image_with(false)
}

// A UHD FMTS disc over `img` whose title `t` plays files `titles[t]` (not scanned: the
// fixture has no playlists).
fn manual_disc(img: &EncryptedBdImage, uk_ro: &[u8], titles: &[&[usize]]) -> Disc {
    let titles = titles
        .iter()
        .enumerate()
        .map(|(t, files)| {
            let extents: Vec<libfreemkv::disc::Extent> = files
                .iter()
                .map(|&f| libfreemkv::disc::Extent {
                    start_lba: img.files[f].0,
                    sector_count: img.files[f].1,
                })
                .collect();
            libfreemkv::DiscTitle {
                selection_evidence: Default::default(),
                playlist: format!("{t:05}.mpls"),
                size_bytes: extents.iter().map(|e| e.sector_count as u64 * 2048).sum(),
                extents,
                ..libfreemkv::DiscTitle::empty()
            }
        })
        .collect();
    let capacity = (img.image.len() / 2048) as u32;
    let hash = libfreemkv::aacs::inf::disc_hash_hex(&libfreemkv::aacs::inf::disc_hash(uk_ro));
    Disc {
        volume_id: "KU_E1_FMTS".into(),
        format: libfreemkv::DiscFormat::Fmts,
        titles,
        aacs: Some(
            libfreemkv::test_util::aacs_state()
                .disc_hash(hash)
                .volume_id(VID)
                .uk_ro(uk_ro.to_vec())
                .build(),
        ),
        encrypted: true,
        ..blank_disc(capacity)
    }
}

/// A clear (decrypted) one-title BD folder under `dir`, the LPCM clip of [`bd_image`].
pub(crate) fn clear_folder(dir: &Path) {
    let file = |rel: &str, bytes: &[u8]| {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, bytes).unwrap();
    };
    let n = CLIP_UNITS * 32;
    let m2ts: Vec<u8> = (0..n)
        .flat_map(|k| lpcm_source_packet(k, n, false))
        .collect();
    file("BDMV/index.bdmv", &[1u8; 64]);
    file("BDMV/PLAYLIST/00000.mpls", &one_item_mpls(b"00000"));
    file("BDMV/CLIPINF/00000.clpi", &minimal_clpi(n));
    file("BDMV/STREAM/00000.m2ts", &m2ts);
}

// A `KeydbThenUnreadable` source answers its own first request, whatever other keydb
// sources were asked before it.
#[test]
fn keydb_then_unreadable_answers_its_first_request() {
    let fx = bd_image(&[Some(K1)], 1);
    let scope = libfreemkv::keys::KeyScope::Titles(vec![0]);
    let specs: &[(Answer, &[[u8; 16]])] =
        &[(Answer::Keydb, &[K2]), (Answer::KeydbThenUnreadable, &[K1])];
    let calls = Calls::default();
    let set = resolve(&fx, scope, specs, &calls);
    assert!(set.is_ok(), "{:?} after {:?}", set.err(), calls.all());
}
// Synthetic complete roster for selection-policy tests, not a real schema parser.
pub(crate) fn authored_episodes(titles: &mut [libfreemkv::DiscTitle], members: &[usize]) {
    let title_count = titles.len();
    let mut identities = std::collections::HashMap::new();
    let mut orders = std::collections::HashMap::new();
    let mut next = 0;
    for &index in members {
        let identity = crate::presentation::identity(&titles[index]);
        let ordinal = identity
            .as_ref()
            .and_then(|id| identities.get(id))
            .copied()
            .unwrap_or_else(|| {
                let ordinal = next;
                next += 1;
                if let Some(id) = identity {
                    identities.insert(id, ordinal);
                }
                ordinal
            });
        orders.insert(index, ordinal);
    }
    for (index, title) in titles.iter_mut().enumerate() {
        title.playlist_id = index as u16;
        title.selection_evidence.episodes = libfreemkv::disc::EpisodeEvidence::Authored {
            roster: "fixture:complete-menu".into(),
            title_count,
            ordinal: orders.get(&index).copied(),
        };
    }
}

/// One clip-identified title with one audio stream (PID 0x1100) in `language`.
pub(crate) fn clip_title(
    id: u16,
    program: &str,
    secs: f64,
    language: &str,
) -> libfreemkv::DiscTitle {
    let mut title = libfreemkv::DiscTitle::empty();
    title.playlist_id = id;
    title.playlist = format!("{id:05}.mpls");
    title.duration_secs = secs;
    title.clips = vec![libfreemkv::Clip {
        marks_on_pes_clock: true,
        clip_id: program.into(),
        in_time: 90,
        out_time: 900_090,
        duration_secs: secs,
        source_packets: 0,
        feed_span: None,
    }];
    title.selection_evidence.segments = ContentSegment::from_clips(&title.clips);
    title
        .streams
        .push(libfreemkv::Stream::Audio(libfreemkv::AudioStream {
            pid: 0x1100,
            codec: libfreemkv::Codec::TrueHd,
            channels: libfreemkv::AudioChannels::Stereo,
            language: language.into(),
            sample_rate: libfreemkv::SampleRate::S48,
            secondary: false,
            purpose: libfreemkv::LabelPurpose::Normal,
            label: Default::default(),
        }));
    title
}

/// A two-hour title whose cells are `extents`, with one audio track.
pub(crate) fn audio_title(extents: &[(u32, u32)], language: &str) -> libfreemkv::DiscTitle {
    let extents: Vec<_> = extents
        .iter()
        .map(|&(start_lba, sector_count)| libfreemkv::disc::Extent {
            start_lba,
            sector_count,
        })
        .collect();
    let mut title = clip_title(0, "a", 7200.0, language);
    title.clips.clear();
    let sectors: u32 = extents.iter().map(|e| e.sector_count).sum();
    title.size_bytes = u64::from(sectors) * 2048;
    title.selection_evidence.segments = ContentSegment::from_cell_extents(&extents);
    title.extents = extents;
    title
}

/// Tag `title`'s one audio stream English and add a German AC-3 one no packet carries: two
/// tracks a mux can mark default.
pub(crate) fn add_german_audio(title: &mut libfreemkv::DiscTitle) {
    for stream in &mut title.streams {
        if let libfreemkv::Stream::Audio(a) = stream {
            a.language = "eng".into();
        }
    }
    title
        .streams
        .push(libfreemkv::Stream::Audio(libfreemkv::AudioStream {
            pid: AUDIO_PID + 1,
            codec: libfreemkv::Codec::Ac3,
            channels: libfreemkv::AudioChannels::Stereo,
            language: "deu".into(),
            sample_rate: libfreemkv::SampleRate::S48,
            secondary: false,
            purpose: libfreemkv::LabelPurpose::Normal,
            label: Default::default(),
        }));
}

/// Each track's language in the MKV at `path`, and whether it is a default track: no
/// `FlagDefault` = 0 (RFC 9559: 0x88, default 1) after its `Language` (0x22B59C).
pub(crate) fn default_flags(path: &Path) -> Vec<(String, bool)> {
    let mkv = std::fs::read(path).unwrap();
    let find = |hay: &[u8], id: &[u8]| hay.windows(id.len()).position(|w| w == id);
    let head = &mkv[..find(&mkv, b"\x1F\x43\xB6\x75").expect("a cluster")];
    let mut tracks = Vec::new();
    let mut rest = head;
    while let Some(at) = find(rest, b"\x22\xB5\x9C\x83") {
        let language = String::from_utf8(rest[at + 4..at + 7].to_vec()).unwrap();
        rest = &rest[at + 7..];
        let entry = &rest[..find(rest, b"\x22\xB5\x9C\x83").unwrap_or(rest.len())];
        tracks.push((language, find(entry, b"\x88\x81\x00").is_none()));
    }
    tracks
}

/// Two cuts of one programme: shared clips "a" and "c" around a per-language "b-<lang>".
/// MainMovie is title 0 (eng) unless German is wanted, then title 1 (deu).
pub(crate) fn branch_titles() -> Vec<libfreemkv::DiscTitle> {
    ["eng", "deu"]
        .into_iter()
        .enumerate()
        .map(|(id, language)| {
            let mut title = clip_title(id as u16, "a", 300.0, language);
            title.clips = ["a", &format!("b-{language}"), "c"]
                .into_iter()
                .map(|clip| libfreemkv::Clip {
                    marks_on_pes_clock: true,
                    clip_id: clip.into(),
                    ..title.clips[0].clone()
                })
                .collect();
            title.selection_evidence.segments = ContentSegment::from_clips(&title.clips);
            title
        })
        .collect()
}

/// Asserts that `$r` is `Err($error)`; `$case` names it in the message.
macro_rules! assert_err {
    ($r:expr, $error:pat) => {
        assert_err!($r, $error, "")
    };
    ($r:expr, $error:pat, $($case:tt)+) => {{
        let r = &$r;
        assert!(matches!(r, Err($error)), "{} {r:?}", format_args!($($case)+));
    }};
}
pub(crate) use assert_err;

/// A disc of `sectors` sectors of `marker`, each starting with its own LBA (zeros alone for
/// marker 0). A read `fail` answers with an error fails.
pub(crate) fn marked(
    sectors: u32,
    marker: u8,
    mut fail: impl FnMut(u32, u16) -> Option<libfreemkv::Error> + Send,
) -> FnReader<impl FnMut(u32, u16, &mut [u8]) -> libfreemkv::Result<()> + Send> {
    fn_reader(sectors, move |lba, count, buf: &mut [u8]| {
        if let Some(e) = fail(lba, count) {
            return Err(e);
        }
        buf.fill(marker);
        if marker != 0 {
            for (at, sector) in (lba..).zip(buf.chunks_mut(2048)) {
                sector[..4].copy_from_slice(&at.to_le_bytes());
            }
        }
        Ok(())
    })
}

/// A disc of `sectors` zeroed sectors that all read.
pub(crate) fn clean(sectors: u32) -> impl SectorSource {
    marked(sectors, 0, |_, _| None)
}

/// A marginal (RECOVERED) read error at `lba`: a sweep skips it without its damage cooldown.
pub(crate) fn marginal(lba: u32) -> libfreemkv::Error {
    libfreemkv::Error::DiscRead {
        sector: lba.into(),
        status: Some(libfreemkv::scsi::SCSI_STATUS_CHECK_CONDITION),
        sense: Some(libfreemkv::scsi::ScsiSense {
            sense_key: libfreemkv::scsi::SENSE_KEY_RECOVERED_ERROR,
            asc: 0x17,
            ascq: 0x01,
        }),
    }
}

/// Fails the first `times` reads that touch sector `bad` as [`marginal`].
pub(crate) fn heals_after(
    bad: u32,
    mut times: u32,
) -> impl FnMut(u32, u16) -> Option<libfreemkv::Error> + Send {
    move |lba, count| {
        let hit = lba <= bad && bad < lba + u32::from(count) && times > 0;
        times -= u32::from(hit);
        hit.then(|| marginal(bad))
    }
}

/// A read the bus lost.
pub(crate) fn dead_bus() -> libfreemkv::Error {
    libfreemkv::Error::ScsiError {
        opcode: libfreemkv::scsi::SCSI_READ_10,
        status: libfreemkv::scsi::SCSI_STATUS_TRANSPORT_FAILURE,
        sense: None,
    }
}

/// Runs of sectors and their status, as a test writes a mapfile down.
pub(crate) type Runs<'a> = &'a [(std::ops::Range<u64>, crate::SectorStatus)];

/// An earlier rip at `iso`: an image of `image_sectors` of `fill` (0 sectors: no image), and a map
/// of `disc` naming the `raw` mode that holds `runs`.
pub(crate) fn plant(
    disc: &Disc,
    iso: &Path,
    (fill, image_sectors): (u8, u32),
    raw: Option<bool>,
    runs: Runs<'_>,
) {
    if image_sectors > 0 {
        std::fs::write(iso, vec![fill; image_sectors as usize * 2048]).unwrap();
    }
    let (path, total) = (disc.mapfile_for(iso), disc.capacity_bytes);
    let mut map = crate::Mapfile::create(&path, total, "t").unwrap();
    if let Some(raw) = raw {
        map.set_raw(raw);
    }
    for (sectors, status) in runs {
        let (pos, len) = (sectors.start * 2048, (sectors.end - sectors.start) * 2048);
        map.record(pos, len, *status).unwrap();
    }
    map.flush().unwrap();
}

/// Changes the map at `path`.
pub(crate) fn edit_map(path: &Path, edit: impl FnOnce(&mut crate::Mapfile)) {
    let mut map = crate::Mapfile::load(path).unwrap();
    edit(&mut map);
    map.flush().unwrap();
}

/// A disc of `sectors` sectors of `fill`. A read `fail` answers with an error fails.
pub(crate) fn filled(
    sectors: u32,
    fill: u8,
    mut fail: impl FnMut(u32, u16) -> Option<libfreemkv::Error> + Send,
) -> impl SectorSource {
    fn_reader(sectors, move |lba, count, buf: &mut [u8]| {
        buf.fill(fill);
        fail(lba, count).map_or(Ok(()), Err)
    })
}

/// A failed read at `lba`: CHECK CONDITION with this sense.
pub(crate) fn sense_error(lba: u32, sense_key: u8, asc: u8) -> libfreemkv::Error {
    libfreemkv::Error::DiscRead {
        sector: lba.into(),
        status: Some(libfreemkv::scsi::SCSI_STATUS_CHECK_CONDITION),
        sense: Some(libfreemkv::scsi::ScsiSense {
            sense_key,
            asc,
            ascq: 0x00,
        }),
    }
}

/// An ordinary bad sector: an unrecovered read error.
pub(crate) fn medium_error(lba: u32) -> libfreemkv::Error {
    sense_error(lba, 0x03, 0x11)
}

/// Whether a read fails, by its first sector and its count.
pub(crate) type Before = Box<dyn FnMut(u32, u16) -> Option<libfreemkv::Error> + Send>;

/// An ISO 9660 volume descriptor of the disc labelled `label`.
pub(crate) fn pvd(label: u8) -> Vec<u8> {
    let mut d = vec![0u8; 2048];
    d[0] = 1;
    d[1..6].copy_from_slice(b"CD001");
    d[6] = 1;
    d[40..72].fill(label);
    d
}

/// The disc labelled `label`, 0x5A outside its descriptor. A read `fail` answers with an error
/// fails.
pub(crate) fn labelled(
    label: u8,
    sectors: u32,
    mut fail: impl FnMut(u32, u16) -> Option<libfreemkv::Error> + Send,
) -> impl SectorSource {
    fn_reader(sectors, move |lba, count, buf: &mut [u8]| {
        buf.fill(0x5A);
        if (lba..lba + u32::from(count)).contains(&16) {
            let at = (16 - lba) as usize * 2048;
            buf[at..at + 2048].copy_from_slice(&pvd(label));
        }
        fail(lba, count).map_or(Ok(()), Err)
    })
}

/// Every read succeeds.
pub(crate) fn all_reads() -> Before {
    Box::new(|_, _| None)
}

/// The `sectors` from `first` on never read.
pub(crate) fn dead_from(first: u32, sectors: u32) -> Before {
    Box::new(move |lba, count| {
        let hit = lba < first + sectors && lba + u32::from(count) > first;
        hit.then(|| medium_error(lba))
    })
}

/// A unit attention of this ASC on the first read, and a bus lost for the reads numbered `lost`.
pub(crate) fn attention_then_lost(asc: u8, lost: std::ops::Range<u32>) -> Before {
    let mut read = 0;
    Box::new(move |lba, _| {
        read += 1;
        match read {
            1 => Some(sense_error(lba, 0x06, asc)),
            _ => lost.contains(&read).then(dead_bus),
        }
    })
}

/// The image of a disc of `disc` sectors labelled `A`, zeros but for its descriptor, cut or grown
/// with 0x77 to `len` sectors.
pub(crate) fn image_of_a(disc: usize, len: usize) -> Vec<u8> {
    let mut image = vec![0u8; disc * 2048];
    image[16 * 2048..17 * 2048].copy_from_slice(&pvd(b'A'));
    image.resize(len * 2048, 0x77);
    image
}

/// Every pass tick reported, in order.
#[derive(Default)]
pub(crate) struct PassTicks(Mutex<Vec<libfreemkv::progress::PassProgress>>);

impl libfreemkv::Events for PassTicks {
    fn event(&self, e: &libfreemkv::Event<'_>) {
        if let libfreemkv::Event::Pass(p) = e {
            self.0.lock().unwrap().push((*p).clone());
        }
    }
}

impl PassTicks {
    pub(crate) fn all(&self) -> Vec<libfreemkv::progress::PassProgress> {
        self.0.lock().unwrap().clone()
    }
}

/// An image of `disc` and its map, in a directory of their own.
pub(crate) struct Rip {
    _dir: tempfile::TempDir,
    pub(crate) disc: Disc,
    pub(crate) iso: PathBuf,
}

impl Rip {
    /// Nothing ripped yet.
    pub(crate) fn of(disc: Disc) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let iso = dir.path().join("disc.iso");
        Rip {
            _dir: dir,
            disc,
            iso,
        }
    }

    /// An earlier rip left `image` and a map that holds `runs`.
    pub(crate) fn left(self, image: &[u8], runs: Runs<'_>) -> Self {
        plant(&self.disc, &self.iso, (0, 0), None, runs);
        std::fs::write(&self.iso, image).unwrap();
        self
    }

    pub(crate) fn edit(self, edit: impl FnOnce(&mut crate::Mapfile)) -> Self {
        edit_map(&self.map_path(), edit);
        self
    }

    pub(crate) fn map_path(&self) -> PathBuf {
        self.disc.mapfile_for(&self.iso)
    }

    pub(crate) fn map(&self) -> crate::Mapfile {
        crate::Mapfile::load(&self.map_path()).unwrap()
    }

    pub(crate) fn image(&self) -> Vec<u8> {
        std::fs::read(&self.iso).unwrap()
    }

    /// The runs of sectors in one of `statuses`, as `(first, count)`.
    pub(crate) fn runs(&self, statuses: &[crate::SectorStatus]) -> Vec<(u64, u64)> {
        let runs = self.map().ranges_with(statuses).into_iter();
        runs.map(|(pos, len)| (pos / 2048, len / 2048)).collect()
    }
}

/// A front end around `reader`: what it does before a patch pass, each time the reader is asked
/// for, and when a transport is lost (`true`: it is back). Keeps the attempts it was asked about.
pub(crate) struct Host<R> {
    pub(crate) reader: R,
    pub(crate) on_reader: Box<dyn FnMut()>,
    pub(crate) on_patch: Vec<Box<dyn FnMut()>>,
    pub(crate) on_lost: Box<dyn FnMut() -> bool>,
    pub(crate) lost: Vec<u32>,
}

impl<R: SectorSource> Host<R> {
    pub(crate) fn of(reader: R) -> Self {
        Host {
            reader,
            on_reader: Box::new(|| {}),
            on_patch: Vec::new(),
            on_lost: Box::new(|| false),
            lost: Vec::new(),
        }
    }

    pub(crate) fn before_patch(mut self, f: impl FnMut() + 'static) -> Self {
        self.on_patch.push(Box::new(f));
        self
    }

    pub(crate) fn when_lost(mut self, f: impl FnMut() -> bool + 'static) -> Self {
        self.on_lost = Box::new(f);
        self
    }
}

impl<R: SectorSource> crate::PassHost for Host<R> {
    fn reader(&mut self) -> &mut dyn SectorSource {
        (self.on_reader)();
        &mut self.reader
    }
    fn recover_transport(&mut self, attempt: u32, _e: &libfreemkv::Error) -> bool {
        self.lost.push(attempt);
        (self.on_lost)()
    }
    fn before_patch(&mut self, _pass: u32) {
        self.on_patch.iter_mut().for_each(|f| f());
    }
}

/// A clear disc of `titles`.
pub(crate) fn disc_of(titles: Vec<libfreemkv::DiscTitle>) -> Disc {
    Disc {
        format: libfreemkv::DiscFormat::Dvd,
        titles,
        content_format: libfreemkv::ContentFormat::DvdPs,
        ..blank_disc(1)
    }
}

/// A Sink that keeps what an extraction reports: its progress ticks and its raw passes.
#[derive(Default)]
pub(crate) struct Ticks {
    progress: Mutex<Vec<(String, u64, u64)>>,
    passes: AtomicUsize,
}

impl crate::Sink for Ticks {
    fn progress(&self, p: &crate::Progress) {
        let tick = (p.pass.to_string(), p.bytes_done, p.bytes_total);
        self.progress.lock().unwrap().push(tick);
    }
    fn event(&self, e: &crate::Event<'_>) {
        if matches!(e, crate::Event::Pass(_)) {
            self.passes.fetch_add(1, Ordering::SeqCst);
        }
    }
}

impl Ticks {
    /// The run reported an extraction of `total` bytes up to its end, never going back.
    pub(crate) fn assert_extracted(&self, total: u64) {
        let ticks = self.progress.lock().unwrap();
        assert_eq!(ticks.last(), Some(&("extract".to_string(), total, total)));
        assert!(ticks.is_sorted_by_key(|t| t.1), "{ticks:?}");
        assert_eq!(self.passes.load(Ordering::SeqCst), ticks.len());
    }
}

fn run_held(
    plan: &crate::Plan,
    (disc, reader): (&Disc, &mut dyn libfreemkv::SectorSource),
    keys: Option<libfreemkv::keys::KeyRing>,
    sink: &dyn crate::Sink,
) -> crate::Result<crate::Report> {
    let with = crate::RunWith {
        keys,
        held: Some(crate::Held::Disc { disc, reader }),
        locked: true,
        ..crate::RunWith::default()
    };
    crate::run_with(plan, with, sink)
}

// One pass of `job` into the image at `iso`, as a front end that holds the disc runs it.
pub(crate) fn run_image(
    disc: &Disc,
    reader: &mut dyn libfreemkv::SectorSource,
    iso: &Path,
    (job, multipass): (&crate::Job, bool),
    sink: &dyn crate::Sink,
) -> crate::Result<crate::CopyResult> {
    let plan = crate::Plan {
        source: "disc://".into(),
        dest: format!("iso://{}", iso.display()),
        titles: job.selection.clone(),
        streams: job.streams.clone(),
        raw: job.raw,
        multipass,
        ..crate::Plan::default()
    };
    match run_held(&plan, (disc, reader), job.keys.clone(), sink)? {
        crate::Report::Image { copy, .. } => Ok(copy),
        other => panic!("an image report: {other:?}"),
    }
}

// The disc's files into the folder at `dest`, as a front end that holds the disc runs it.
pub(crate) fn run_tree(
    disc: &Disc,
    reader: &mut dyn libfreemkv::SectorSource,
    dest: &Path,
    (force, keys): (bool, Option<&libfreemkv::keys::KeyRing>),
    sink: &dyn crate::Sink,
) -> crate::Result<libfreemkv::ExtractResult> {
    let plan = crate::Plan {
        source: "disc://".into(),
        dest: format!("dir://{}", dest.display()),
        force,
        ..crate::Plan::default()
    };
    match run_held(&plan, (disc, reader), keys.cloned(), sink)? {
        crate::Report::Tree { extract } => Ok(extract),
        other => panic!("a tree report: {other:?}"),
    }
}
