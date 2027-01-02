use super::*;
use crate::test_fixtures::{Answer, Calls, K1, bd_image_sized, dead_bus, fn_reader, resolve};
use libfreemkv::error::{Error, Result};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

const MS: Duration = Duration::from_millis(1);

/// A disc of readable sectors but for the sets below. A conditional sector reads only in the
/// drive state its technique brings about, so recovering it proves the technique was used.
#[derive(Default)]
struct FakeDisc {
    /// Never read: an ordinary bad sector.
    dead: HashSet<u32>,
    /// Answer with a wedge-family sense: the drive's fast-fail state.
    wedge: HashSet<u32>,
    /// A read covering this LBA answers this error.
    refuse: Option<(u32, fn() -> Error)>,
    /// Read only at the minimum spindle speed.
    slow_only: HashSet<u32>,
    /// Read only on the Nth physical (FUA) attempt: a cached re-read never gets there.
    fua_need: HashMap<u32, u32>,
    fua_seen: HashMap<u32, u32>,
    /// Read only when the head comes from a higher LBA.
    dir_reverse_only: HashSet<u32>,
    /// Read only when the sector before was the last one accessed (servo primed).
    prime_only: HashSet<u32>,
    /// Every transfer comes back one sector short.
    short: bool,
    /// Sectors per decrypt unit; 0 for none.
    unit: u64,
    /// In sectors; 0 for unknown.
    capacity: u32,
    speed: u16,
    /// The last sector accessed, whether it read or not.
    last_lba: Option<u32>,
    /// Advanced by `per_read` for each read: no test sleeps.
    clock_nanos: Arc<AtomicU64>,
    per_read: Duration,
    /// Raises `halt` as this read ends.
    halt_after: Option<u64>,
    halt: Arc<AtomicBool>,
    reads: u64,
    /// Reads past `capacity`. A real drive answers those with ILLEGAL REQUEST, a wedge-family
    /// sense, so a handler that issues one feeds its own wedge detector.
    past_end: u64,
    /// `(recovery, fua)` of every read.
    modes: Vec<(bool, bool)>,
    /// Every `SET CD SPEED`.
    speed_sets: Vec<u16>,
}

impl FakeDisc {
    fn read_one(&mut self, l: u32, prev: Option<u32>, fua: bool) -> Result<()> {
        if self.wedge.contains(&l) {
            // The BU40N's fast-fail: ILLEGAL REQUEST 0x05/0x24, no bus fault.
            return Err(Error::ScsiError {
                opcode: libfreemkv::scsi::SCSI_READ_10,
                status: 0x02,
                sense: Some(libfreemkv::scsi::ScsiSense {
                    sense_key: libfreemkv::scsi::SENSE_KEY_ILLEGAL_REQUEST,
                    asc: 0x24,
                    ascq: 0x00,
                }),
            });
        }
        let landed = match self.fua_need.get(&l) {
            Some(need) if fua => {
                let seen = self.fua_seen.entry(l).or_insert(0);
                *seen += 1;
                *seen >= *need
            }
            need => need.is_none(),
        };
        let reads = landed
            && !self.dead.contains(&l)
            && (!self.slow_only.contains(&l) || self.speed == SPEED_MIN_KBS)
            && (!self.dir_reverse_only.contains(&l) || prev.is_some_and(|p| p > l))
            && (!self.prime_only.contains(&l) || prev == l.checked_sub(1));
        if reads { Ok(()) } else { Err(bad_sector(l)) }
    }
}

impl PatchReader for FakeDisc {
    fn unit_block_end(&self, start: u64, end: u64) -> u64 {
        let head = end - end % self.unit.max(1);
        if head > start { head } else { end }
    }
}

impl SectorSource for FakeDisc {
    fn read_sectors(
        &mut self,
        lba: u32,
        count: u16,
        buf: &mut [u8],
        recovery: bool,
    ) -> Result<usize> {
        self.read_sectors_fua(lba, count, buf, recovery, false)
    }

    fn capacity_sectors(&self) -> u32 {
        self.capacity
    }

    fn read_sectors_fua(
        &mut self,
        lba: u32,
        count: u16,
        buf: &mut [u8],
        recovery: bool,
        fua: bool,
    ) -> Result<usize> {
        let end = lba + u32::from(count);
        self.reads += 1;
        self.modes.push((recovery, fua));
        self.past_end += u64::from(self.capacity != 0 && end > self.capacity);
        let nanos = self.per_read.as_nanos() as u64;
        self.clock_nanos.fetch_add(nanos, Ordering::Relaxed);
        if self.halt_after == Some(self.reads) {
            self.halt.store(true, Ordering::Relaxed);
        }
        let prev = self.last_lba.replace(end - 1);
        if let Some((at, error)) = self.refuse
            && (lba..end).contains(&at)
        {
            return Err(error());
        }
        for l in lba..end {
            self.read_one(l, prev, fua)?;
        }
        let bytes = (usize::from(count) - usize::from(self.short)) * SECTOR as usize;
        buf[..bytes].fill(7);
        Ok(bytes)
    }

    fn set_speed(&mut self, kbs: u16) {
        self.speed = kbs;
        self.speed_sets.push(kbs);
    }
}

/// An ordinary bad sector: CHECK CONDITION, no sense.
fn bad_sector(l: u32) -> Error {
    Error::DiscRead {
        sector: l.into(),
        status: Some(0x02),
        sense: None,
    }
}

/// Every recovered span, in sectors.
#[derive(Default)]
struct RecordSink(BTreeMap<u64, u64>);

impl RecoverySink for RecordSink {
    fn recovered(&mut self, pos: u64, buf: &[u8]) -> Result<()> {
        self.0.insert(pos / SECTOR, buf.len() as u64 / SECTOR);
        Ok(())
    }
}

/// A disc, what handlers recovered from it, and the sectors still bad. What the pass carries
/// from one section to the next (the wedge streak, the spindle speed) is carried here too.
struct Rig<S = RecordSink> {
    disc: FakeDisc,
    sink: S,
    bad: SubRanges,
    wedge_streak: u32,
    cur_speed: u16,
    fatal: Option<Error>,
}

fn section(first: u64, sectors: u64) -> SubRanges {
    SubRanges::from_section(first * SECTOR, sectors * SECTOR)
}

/// A clean disc with `sectors` bad ones from `first` on, 1 ms a read.
fn rig(first: u64, sectors: u64) -> Rig {
    rig_into(RecordSink::default(), section(first, sectors))
}

fn rig_into<S: RecoverySink>(sink: S, bad: SubRanges) -> Rig<S> {
    Rig {
        disc: FakeDisc {
            speed: SPEED_MAX_KBS,
            per_read: MS,
            ..Default::default()
        },
        sink,
        bad,
        wedge_streak: 0,
        cur_speed: SPEED_MAX_KBS,
        fatal: None,
    }
}

fn ctx_over<'a>(
    reader: &'a mut dyn PatchReader,
    sink: &'a mut dyn RecoverySink,
    now: &'a dyn Fn() -> Instant,
) -> HandlerCtx<'a> {
    HandlerCtx {
        reader,
        sink,
        now,
        halt: None,
        tick: None,
        unproductive: 0,
        fatal: None,
        wedge_streak: 0,
        cur_speed: SPEED_MAX_KBS,
        witness: None,
    }
}

impl<S: RecoverySink> Rig<S> {
    fn with<T>(&mut self, f: impl FnOnce(&mut HandlerCtx<'_>, &mut SubRanges) -> T) -> T {
        let (clock, base) = (self.disc.clock_nanos.clone(), Instant::now());
        let now = move || base + Duration::from_nanos(clock.load(Ordering::Relaxed));
        let halt = self.disc.halt.clone();
        let mut ctx = HandlerCtx {
            halt: Some(&halt),
            wedge_streak: self.wedge_streak,
            cur_speed: self.cur_speed,
            ..ctx_over(&mut self.disc, &mut self.sink, &now)
        };
        let out = f(&mut ctx, &mut self.bad);
        self.wedge_streak = ctx.wedge_streak;
        self.cur_speed = ctx.cur_speed;
        self.fatal = ctx.fatal.take();
        out
    }

    fn run_for(&mut self, budget: Duration, mut h: Box<dyn SectionHandler>) -> HandlerOutcome {
        self.with(|ctx, bad| {
            let deadline = (ctx.now)() + budget;
            h.recover(ctx, bad, deadline)
        })
    }

    fn run(&mut self, handler: Box<dyn SectionHandler>) -> HandlerOutcome {
        self.run_for(Duration::from_secs(3600), handler)
    }

    /// The handlers one after the other, as a pass runs them.
    fn chain<const N: usize>(&mut self, h: [Box<dyn SectionHandler>; N]) -> HandlerOutcome {
        self.with(|ctx, bad| {
            let (now, mut scores) = (ctx.now, HandlerScoreboard::default());
            let deadline = |_: &SubRanges| now() + Duration::from_secs(3600);
            run_handlers(ctx, &mut Vec::from(h), bad, &mut scores, deadline)
        })
    }

    /// One read of `count` sectors into the sink.
    fn read(&mut self, pos: u64, count: u16) -> ReadHit {
        let mut buf = [0u8; 2 * SECTOR as usize];
        self.with(|ctx, _| read_span(ctx, &mut buf, pos, count, ReadParams::fast()))
    }

    /// The sectors still bad, as `(first, count)`.
    fn left(&self) -> Vec<(u64, u64)> {
        let ranges = self.bad.ranges().iter();
        ranges.map(|&(p, l)| (p / SECTOR, l / SECTOR)).collect()
    }
}

impl Rig {
    /// The recovered spans, as `(first, count)`.
    fn got(&self) -> Vec<(u64, u64)> {
        self.sink.0.iter().map(|(&p, &l)| (p, l)).collect()
    }
}

fn forward(params: ReadParams) -> Box<dyn SectionHandler> {
    let direction = Direction::Forward;
    Box::new(Linear { direction, params })
}

fn reverse(params: ReadParams) -> Box<dyn SectionHandler> {
    let direction = Direction::Reverse;
    Box::new(Linear { direction, params })
}

fn bisect(params: ReadParams) -> Box<dyn SectionHandler> {
    Box::new(Bisect { params })
}

fn oscillate(params: ReadParams) -> Box<dyn SectionHandler> {
    Box::new(Oscillate { params })
}

fn cache_prime(params: ReadParams) -> Box<dyn SectionHandler> {
    Box::new(CachePrime { params })
}

fn speed_sweep(params: ReadParams) -> Box<dyn SectionHandler> {
    Box::new(SpeedSweep { params })
}

fn jump(params: ReadParams) -> Box<dyn SectionHandler> {
    Box::new(Jump { params })
}

fn fast() -> ReadParams {
    ReadParams::fast()
}

fn deep() -> ReadParams {
    ReadParams::deep()
}

fn deep_at(speed: SpeedPref, fua: bool) -> ReadParams {
    ReadParams {
        speed,
        fua,
        timeout: TimeoutPref::Deep,
    }
}

// ── One read ──

// A Good answer with no read behind it would count as a recovery, in a release build too.
#[test]
fn read_span_refuses_an_empty_or_unaligned_span_as_a_failed_read() {
    for (case, pos, count) in [("empty", 0, 0), ("unaligned", 1024, 1)] {
        let mut rig = rig(0, 4);
        assert!(matches!(rig.read(pos, count), ReadHit::Bad), "{case}");
        assert!(rig.got().is_empty(), "{case}");
        assert_eq!(rig.disc.reads, 0, "{case}: refused before any read");
    }
}

#[test]
fn a_span_is_handed_to_the_sink_only_when_committed_and_whole() {
    for (short, commit, got) in [
        (false, false, vec![]),
        (false, true, vec![(0, 2)]),
        (true, false, vec![]),
        (true, true, vec![]),
    ] {
        let mut rig = rig(0, 4);
        rig.disc.short = short;
        let mut buf = [0u8; 2 * SECTOR as usize];
        let hit = rig.with(|ctx, _| read_span_as(ctx, &mut buf, 0, 2, fast(), commit));
        assert_eq!(matches!(hit, ReadHit::Good), !short, "commit={commit}");
        assert_eq!(rig.got(), got, "short={short} commit={commit}");
    }
}

// Fast scouts ask for the short timeout, deep reads for the ECC budget, and
// FUA reaches the drive only when the params ask for it.
#[test]
fn read_params_reach_the_drive_as_recovery_and_fua_flags() {
    let fua_fast = ReadParams {
        fua: true,
        ..fast()
    };
    for (params, mode) in [
        (fast(), (false, false)),
        (deep(), (true, false)),
        (fua_fast, (false, true)),
    ] {
        let mut rig = rig(0, 1);
        assert_eq!(rig.run(forward(params)), HandlerOutcome::Complete);
        assert_eq!(rig.disc.modes, [mode]);
    }
}

// run_handlers restores max speed after a min-speed handler, and read_span
// programs the spindle only when the wanted speed changes (not per read).
#[test]
fn spindle_speed_is_set_on_change_and_restored_after_a_handler() {
    let mut rig = rig(0, 96);
    rig.disc.dead = (0..96).collect();
    let out = rig.chain([forward(deep_at(SpeedPref::Min, false)), forward(fast())]);
    assert_eq!(out, HandlerOutcome::Remaining);
    assert_eq!(rig.cur_speed, SPEED_MAX_KBS);
    assert_eq!(rig.disc.reads, 6, "three batches per handler");
    assert_eq!(
        rig.disc.speed_sets,
        [SPEED_MIN_KBS, SPEED_MAX_KBS],
        "one SET CD SPEED for three min-speed reads, one restore after"
    );
}

#[test]
fn timed_out_ignores_the_stall_streak_and_follows_the_deadline() {
    rig(0, 1).with(|ctx, _| {
        ctx.unproductive = UNPRODUCTIVE_YIELD;
        let t0 = (ctx.now)();
        assert!(ctx.past(t0 + Duration::from_secs(1)), "honours the streak");
        assert!(ctx.timed_out(t0), "at the deadline");
        assert!(!ctx.timed_out(t0 + Duration::from_secs(1)), "before it");
    });
}

#[test]
fn helpers_without_units_step_as_before() {
    rig(0, 1).with(|ctx, _| {
        assert_eq!(ctx.block_end(0, 32 * SECTOR, 100 * SECTOR), 32 * SECTOR);
        assert_eq!(ctx.block_start(100 * SECTOR, 32 * SECTOR, 0), 68 * SECTOR);
        let p = 40 * SECTOR;
        assert_eq!((ctx.unit_start(p), ctx.unit_end(p)), (p, p + SECTOR));
    });
}

// ── What each handler recovers ──

// THE bug: a dead front must not keep forward linear from the readable tail.
#[test]
fn linear_forward_front_dead_still_reaches_readable_tail() {
    let mut rig = rig(0, 40);
    rig.disc.dead = (0..32).collect();
    assert_eq!(rig.run(forward(deep())), HandlerOutcome::Remaining);
    assert_eq!(rig.left(), [(0, 32)], "the dead batch stays");
    assert_eq!(rig.got(), [(32, 8)], "the tail comes back as one batch");
}

// Sector 40 is in the middle batch and reads only from above.
#[test]
fn linear_reverse_recovers_a_batch_forward_cannot_approach() {
    for (direction, out, left) in [
        (
            Direction::Forward,
            HandlerOutcome::Remaining,
            vec![(32, 32)],
        ),
        (Direction::Reverse, HandlerOutcome::Complete, vec![]),
    ] {
        let mut rig = rig(0, 96);
        rig.disc.dir_reverse_only = [40].into();
        let params = deep();
        assert_eq!(rig.run(Box::new(Linear { direction, params })), out);
        assert_eq!(rig.left(), left);
        let middle = rig.got().contains(&(32, 32));
        assert_eq!(middle, left.is_empty(), "the batch comes back whole");
    }
}

// At 1 s a read and 3 s in all, a handler stops after some three batches of 1000 sectors.
#[test]
fn linear_honors_deadline_and_returns_promptly() {
    let mut rig = rig(0, 1000);
    rig.disc.per_read = Duration::from_secs(1);
    let out = rig.run_for(Duration::from_secs(3), forward(fast()));
    assert_eq!(out, HandlerOutcome::Remaining);
    assert!(rig.disc.reads <= 5, "{} reads", rig.disc.reads);
    assert!(!rig.bad.is_empty(), "should not have drained the range");
}

#[test]
fn bisect_leaves_only_the_dead_sectors() {
    for (case, sectors, dead, reads) in [
        ("a good middle", 9, vec![0, 1, 2, 3, 5, 6, 7, 8], None),
        ("both halves around a dead middle", 9, vec![4], None),
        (
            "left of a dead edge found going backward",
            21,
            vec![5],
            None,
        ),
        ("two in one batch", 10, vec![3, 7], None),
        // A good halved read must not go back to a full batch while the bad sector is still
        // ahead: that re-reads the sector just located, once per success.
        (
            "an edge it located is not read again",
            128,
            vec![96],
            Some(26),
        ),
    ] {
        let mut rig = rig(0, sectors);
        rig.disc.dead = dead.iter().copied().collect();
        assert_eq!(rig.run(bisect(fast())), HandlerOutcome::Remaining, "{case}");
        let left = rig.left();
        let left = left.iter().flat_map(|&(p, n)| p as u32..(p + n) as u32);
        assert_eq!(left.collect::<Vec<_>>(), dead, "{case}");
        let n = rig.disc.reads;
        assert!(reads.is_none_or(|reads| reads == n), "{case}: {n} reads");
    }
}

// The walk grows back to full batches once it is past the failed span.
#[test]
fn bisect_returns_to_full_batches_past_a_marginal_sector() {
    let mut rig = rig(0, 1000);
    rig.disc.fua_need = [(501, 6)].into();
    let params = ReadParams {
        fua: true,
        ..fast()
    };
    rig.run(bisect(params));
    assert!(rig.bad.is_empty());
    assert!(rig.disc.reads <= 45, "{} reads", rig.disc.reads);
}

// Each technique against the one sector only it can read: the handlers before it leave it bad.
#[test]
fn each_technique_recovers_the_sector_the_others_miss() {
    use SpeedPref::{Max, Min};
    type Case = (
        &'static str,
        fn(&mut FakeDisc),
        Vec<Box<dyn SectionHandler>>,
        Box<dyn SectionHandler>,
        u64,
    );
    let cases: [Case; 6] = [
        (
            "min-speed Linear",
            |d| d.slow_only = [13].into(),
            vec![forward(deep())],
            forward(deep_at(Min, false)),
            1,
        ),
        (
            "SpeedSweep, max then min",
            |d| d.slow_only = [13].into(),
            vec![forward(deep())],
            speed_sweep(deep()),
            2,
        ),
        // A cached miss does not even count as a physical attempt.
        (
            "the second FUA read",
            |d| d.fua_need = [(13, 2)].into(),
            vec![
                forward(deep()),
                forward(deep()),
                forward(deep_at(Max, true)),
            ],
            reverse(deep_at(Max, true)),
            1,
        ),
        (
            "min speed and FUA",
            |d| {
                d.slow_only = [13].into();
                d.fua_need = [(13, 1)].into();
            },
            vec![forward(deep_at(Max, true)), forward(deep_at(Min, false))],
            forward(deep_at(Min, true)),
            1,
        ),
        (
            "Oscillate, from above",
            |d| d.dir_reverse_only = [13].into(),
            vec![forward(deep())],
            oscillate(deep()),
            4,
        ),
        (
            "CachePrime, after the sector before",
            |d| d.prime_only = [13].into(),
            vec![forward(deep())],
            cache_prime(deep()),
            2,
        ),
    ];
    for (case, set_up, misses, lands, reads) in cases {
        let mut rig = rig(13, 1);
        set_up(&mut rig.disc);
        for handler in misses {
            let name = handler.name();
            let out = rig.run(handler);
            assert_eq!(out, HandlerOutcome::Remaining, "{case}: {name}");
            assert_eq!(rig.left(), [(13, 1)], "{case}: {name}");
        }
        rig.disc.reads = 0;
        assert_eq!(rig.run(lands), HandlerOutcome::Complete, "{case}");
        assert!(rig.bad.is_empty(), "{case}");
        // A sector read only to warm up, outside the bad set, is never written.
        assert_eq!(rig.got(), [(13, 1)], "{case}");
        assert_eq!(rig.disc.reads, reads, "{case}");
    }
}

// Jump: after JUMP_AFTER_FAILS dead batches it skips to the middle of what is
// left, recovers the readable tail, and leaves the skipped span bad.
#[test]
fn jump_skips_half_the_remainder_and_recovers_the_tail() {
    let mut rig = rig(0, 200);
    rig.disc.dead = (0..64).collect();
    assert_eq!(rig.run(jump(fast())), HandlerOutcome::Remaining);
    // Dead [0,32) and [32,64), then a jump by half of the 168 sectors left from 32.
    assert_eq!(rig.disc.reads, 5);
    assert_eq!(rig.left(), [(0, 116)], "skipped span stays bad");
    assert_eq!(rig.got(), [(116, 32), (148, 32), (180, 20)]);
}

#[test]
fn cache_prime_reads_an_island_in_whole_batches_inside_the_island() {
    for (island, reads) in [(4, 1), (BATCH_SECTORS + 10, 2)] {
        let mut rig = rig(0, island);
        rig.disc.capacity = island as u32;
        assert_eq!(rig.run(cache_prime(fast())), HandlerOutcome::Complete);
        assert_eq!(rig.disc.past_end, 0, "{island} sectors");
        assert_eq!(rig.disc.reads, reads, "{island} sectors");
    }
}

// A sector already handed to the sink must never be left in the residual bad set: the final
// tier would record NonTrimmed over bytes that were read.
#[test]
fn oscillate_never_leaves_a_sector_it_recovered_in_the_bad_set() {
    // The prime above sector 1 is sector 2. The budget ends with the four reads of sector 1
    // (below, target, above, target), before sector 2 is read on its own account.
    let mut rig = rig(1, 2);
    rig.disc.dead = [1].into();
    rig.disc.per_read = Duration::from_secs(1);
    let out = rig.run_for(Duration::from_secs(4), oscillate(deep()));
    assert_eq!(out, HandlerOutcome::Remaining);
    assert_eq!(rig.got(), [(2, 1)], "the prime recovered sector 2");
    assert_eq!(rig.left(), [(1, 1)]);
}

// Sector 6 comes back as the prime above the dead sector 5: it is not read again.
#[test]
fn oscillate_does_not_reread_a_sector_its_prime_recovered() {
    let mut rig = rig(5, 3);
    rig.disc.dead = [5].into();
    assert_eq!(rig.run(oscillate(fast())), HandlerOutcome::Remaining);
    assert_eq!(rig.left(), [(5, 1)]);
    assert_eq!(rig.got(), [(6, 1), (7, 1)]);
    // 4, 5, 6, 5 for the dead sector, then 6 and 7 for the last one.
    assert_eq!(rig.disc.reads, 6);
}

// Nothing is above the last sector: a prime there comes back ILLEGAL REQUEST and feeds the
// wedge detector.
#[test]
fn oscillate_does_not_prime_past_the_end_of_the_disc() {
    let mut rig = rig(19, 1);
    rig.disc.capacity = 20;
    rig.disc.dead = [19].into();
    assert_eq!(rig.run(oscillate(deep())), HandlerOutcome::Remaining);
    assert_eq!(rig.disc.past_end, 0);
}

#[test]
fn prime_above_is_in_range_treats_an_unknown_capacity_as_no_bound() {
    for (sector, capacity, in_range) in [(19, 0, true), (18, 20, true), (19, 20, false)] {
        let got = prime_above_is_in_range(sector * SECTOR, capacity);
        assert_eq!(got, in_range, "{sector} of {capacity}");
    }
}

#[test]
fn handler_names_carry_their_kind_and_read_params() {
    let p = fast();
    assert_eq!(jump(p).name(), format!("jump:{}", p.tag()));
    assert_eq!(speed_sweep(p).name(), "speedsweep:maxmin:fast");
    assert_eq!(cache_prime(p).name(), format!("cacheprime:{}", p.tag()));
}

// ── The chain ──

// Linear leaves a failing batch whole (no per-sector grind); Bisect after it takes what reads.
#[test]
fn chain_recovers_readable_in_a_dead_batch_leaving_only_dead() {
    let mut rig = rig(0, 16);
    rig.disc.dead = [0, 15].into();
    for linear in [reverse(deep()), forward(deep())] {
        rig.run(linear);
        assert_eq!(rig.left(), [(0, 16)], "linear leaves the batch whole");
    }
    let out = rig.chain([reverse(deep()), forward(deep()), bisect(fast())]);
    assert_eq!(out, HandlerOutcome::Remaining);
    assert_eq!(rig.left(), [(0, 1), (15, 1)]);
}

#[test]
fn coordinator_completes_when_no_dead_sectors() {
    let mut rig = rig(0, 64);
    assert_eq!(rig.chain([forward(fast())]), HandlerOutcome::Complete);
    assert!(rig.bad.is_empty());
}

// The caller un-wedges the drive.
#[test]
fn transport_fault_short_circuits() {
    let mut rig = rig(0, 8);
    rig.disc.refuse = Some((5, dead_bus));
    assert_eq!(rig.run(forward(fast())), HandlerOutcome::TransportFault);
}

// A non-read error (here a key stop) ends the chain Fatal with the error kept,
// never as a transport fault (which the pass reads as a dead bus to spin-cycle).
#[test]
fn a_non_read_error_ends_the_chain_fatal_not_as_a_transport_fault() {
    let mut rig = rig(0, 64);
    rig.disc.refuse = Some((0, || Error::WholeDiscKeyMissing));
    let out = rig.chain([forward(fast()), bisect(fast())]);
    assert_eq!(out, HandlerOutcome::Fatal);
    let kept = matches!(rig.fatal, Some(Error::WholeDiscKeyMissing));
    assert!(kept, "{:?}", rig.fatal);
    assert_eq!(rig.left(), [(0, 64)], "nothing claimed recovered");
}

// A Stop landing mid-read comes back as `Error::Halted`: the read stays bad and the
// halt check ends the chain Halted, never Fatal (which would fail a stopped pass).
#[test]
fn a_read_the_stop_interrupts_ends_the_chain_halted() {
    let mut rig = rig(0, 64);
    rig.disc.halt_after = Some(1);
    rig.disc.refuse = Some((0, || Error::Halted));
    assert_eq!(rig.chain([forward(fast())]), HandlerOutcome::Halted);
    assert!(rig.fatal.is_none(), "{:?}", rig.fatal);
    assert_eq!(rig.left(), [(0, 64)], "nothing claimed recovered");
}

// A handler checks for a Stop between reads, not once per sector: each read may take a whole
// deep timeout, up to a minute.
#[test]
fn a_stop_ends_a_handler_before_its_next_read() {
    for (case, handler, after) in [
        ("linear, before any read", forward(fast()), 0),
        ("oscillate, after the prime below", oscillate(fast()), 1),
        ("oscillate, after the forward target", oscillate(fast()), 2),
        ("oscillate, after the prime above", oscillate(fast()), 3),
        ("speed sweep, between max and min", speed_sweep(fast()), 1),
    ] {
        let mut rig = rig(5, 2);
        rig.disc.dead = [5].into();
        rig.disc.halt_after = Some(after);
        rig.disc.halt.store(after == 0, Ordering::Relaxed);
        assert_eq!(rig.run(handler), HandlerOutcome::Halted, "{case}");
        assert_eq!(rig.disc.reads, after, "{case}");
    }
}

/// Refuses every span, as the patch sink does once its consumer is gone.
#[derive(Default)]
struct RefusingSink {
    calls: u32,
}
impl RecoverySink for RefusingSink {
    fn recovered(&mut self, _pos: u64, _buf: &[u8]) -> Result<()> {
        self.calls += 1;
        Err(Error::PipelineConsumerGone)
    }
}

// A sink that can no longer write ends the chain at once: no more drive reads
// into a dead sink, and the refused span stays bad (it was never written).
#[test]
fn a_refusing_sink_stops_the_chain_and_keeps_the_span_bad() {
    let mut rig = rig_into(RefusingSink::default(), section(0, 96));
    let out = rig.chain([forward(fast()), reverse(fast())]);
    assert_eq!(out, HandlerOutcome::Fatal);
    assert!(matches!(rig.fatal, Some(Error::PipelineConsumerGone)));
    assert_eq!(rig.disc.reads, 1, "no read after the sink refused");
    assert_eq!(rig.sink.calls, 1);
    assert_eq!(rig.left(), [(0, 96)], "an unwritten span stays bad");
}

// ── The wedge detector ──

fn tier_0() -> [Box<dyn SectionHandler>; 4] {
    let p = fast();
    [bisect(p), jump(p), reverse(p), forward(p)]
}

// The 2026-07-01 incident: a fast-fail wedge taken for bad sectors, grinding a dead drive for
// 28 minutes. The streak lives across handlers, each of which yields before it is full.
#[test]
fn wedged_drive_aborts_fast_instead_of_grinding() {
    let mut rig = rig(0, 1000);
    rig.disc.wedge = (0..1000).collect();
    assert_eq!(rig.chain(tier_0()), HandlerOutcome::TransportFault);
    // No sooner (that abandons a recoverable disc), no later (that grinds a dead drive).
    assert_eq!(rig.disc.reads, 16, "WEDGE_ABORT_STREAK");
}

// An uncorrectable sector reports a wedge-family sense too, but slowly, after real ECC work.
#[test]
fn slow_hardware_error_media_does_not_false_trip_wedge_abort() {
    let mut rig = rig(0, 1000);
    rig.disc.per_read = 600 * MS;
    rig.disc.wedge = (0..1000).collect();
    assert_ne!(rig.chain(tier_0()), HandlerOutcome::TransportFault);
    assert_eq!(rig.wedge_streak, 0);
}

// Two handlers build a streak of at most 8 in one section: only a streak carried from section
// to section catches the wedge.
#[test]
fn wedge_streak_persists_across_sections_for_tier1() {
    let mut rig = rig(0, 100);
    rig.disc.wedge = (0..4000).collect();
    let caught = (0..6).find(|&n| {
        rig.bad = section(n * 100, 100);
        let out = rig.chain([reverse(deep()), forward(deep())]);
        out == HandlerOutcome::TransportFault
    });
    assert!(caught.is_some_and(|n| n >= 1), "caught on {caught:?}");
}

// WEDGE_FASTFAIL_MS is exclusive: a wedge sense back in 499 ms counts toward
// the abort streak, one back in exactly 500 ms does not.
#[test]
fn the_wedge_fast_fail_gate_is_strictly_below_500_ms() {
    for (ms, want) in [(499, 1), (500, 0)] {
        let mut rig = rig(0, 1);
        rig.disc.per_read = Duration::from_millis(ms);
        rig.disc.wedge = [0].into();
        assert!(matches!(rig.read(0, 1), ReadHit::Bad));
        assert_eq!(rig.wedge_streak, want, "a wedge sense back in {ms} ms");
    }
}

// Only an unbroken run of wedge senses ends the pass: a good read, or an ordinary bad one,
// starts the count again.
#[test]
fn a_read_that_is_not_a_wedge_resets_the_streak() {
    for dead in [vec![], vec![1]] {
        let mut rig = rig(0, 2);
        rig.disc.wedge = [0].into();
        rig.disc.dead = dead.iter().copied().collect();
        for (sector, count) in [(0, 15), (1, 1), (0, 15)] {
            for _ in 0..count {
                let hit = rig.read(sector * SECTOR, 1);
                assert!(!matches!(hit, ReadHit::Transport), "dead {dead:?}");
            }
        }
    }
}

// ── A warm-up read that is refused ──

// The bad sectors `(first, count)` with sector `at` refused with `error`: the outcome, and
// whether an error was left to fail the pass.
fn run_refused(
    handler: Box<dyn SectionHandler>,
    (first, count): (u64, u64),
    dead: &[u32],
    (at, error): (u32, fn() -> Error),
) -> (HandlerOutcome, bool) {
    let mut rig = rig(first, count);
    rig.disc.dead = dead.iter().copied().collect();
    rig.disc.refuse = Some((at, error));
    (rig.run(handler), rig.fatal.is_some())
}

#[test]
fn a_warm_up_sector_no_key_opens_does_not_end_the_chain() {
    let errors: [fn() -> Error; 2] = [|| Error::DecryptFailed, || Error::WholeDiscKeyMissing];
    for e in errors {
        let below = run_refused(cache_prime(fast()), (16, 1), &[], (15, e));
        assert_eq!(below, (HandlerOutcome::Complete, false), "{}", e());
        let below = run_refused(oscillate(fast()), (16, 1), &[], (15, e));
        assert_eq!(below, (HandlerOutcome::Complete, false), "{}", e());
        let above = run_refused(oscillate(fast()), (16, 1), &[16], (17, e));
        assert_eq!(above, (HandlerOutcome::Remaining, false), "{}", e());
    }
}

#[test]
fn a_warm_up_read_still_ends_the_chain_on_other_faults() {
    let prime = |set, e: fn() -> Error| run_refused(cache_prime(fast()), set, &[], (15, e));
    let ended = prime((16, 1), || Error::SourceTerminated);
    assert_eq!(ended, (HandlerOutcome::Fatal, true));
    let bus = prime((16, 1), dead_bus);
    assert_eq!(bus.0, HandlerOutcome::TransportFault);
    // A sector that is itself being recovered is a real read.
    let bad = prime((15, 2), || Error::DecryptFailed);
    assert_eq!(bad, (HandlerOutcome::Fatal, true));
}

// A refusal that followed a read shows the drive answers; a unit cut at its front is refused
// unread and shows nothing.
#[test]
fn a_refused_warm_up_resets_the_wedge_streak_only_if_it_was_read() {
    type Refusal = fn() -> Error;
    let rows: [(Refusal, u32, u64, u32); 4] = [
        (|| Error::WholeDiscKeyMissing, 14, 1, 0),
        (|| Error::DecryptFailed, 14, 3, 0),
        // The head of its unit, which was read all the same.
        (|| Error::DecryptFailed, 15, 3, 0),
        (|| Error::DecryptFailed, 14, 1, 15),
    ];
    for (e, at, unit, want) in rows {
        let mut rig = rig(16, 1);
        rig.disc.refuse = Some((at, e));
        rig.disc.unit = unit;
        rig.wedge_streak = 15;
        let mut buf = [0u8; SECTOR as usize];
        let pos = u64::from(at) * SECTOR;
        let hit = rig.with(|ctx, bad| prime_read(ctx, &mut buf, pos, fast(), bad));
        assert!(matches!(hit, ReadHit::Bad), "{}", e());
        assert_eq!(rig.wedge_streak, want, "{} at {at} unit {unit}", e());
    }
}

// ── The scorecard ──

// The residual hardens mid-pass, so leadership must hand off: a cumulative rate would keep the
// early winner in front for ever.
#[test]
fn scorecard_decays_so_a_late_starter_overtakes_an_early_winner() {
    let mut sb = HandlerScoreboard::default();
    let dt = Duration::from_secs(1);
    sb.record("early", 1_000_000_000, dt);
    sb.record("late", 0, dt);
    assert!(sb.rank("early") > sb.rank("late"));
    // By cumulative rate early would still lead: 1e9/13 s to 12e6/13 s.
    for _ in 0..12 {
        sb.record("early", 0, dt);
        sb.record("late", 1_000_000, dt);
    }
    let (early, late) = (sb.rank("early"), sb.rank("late"));
    assert!(late > early, "late={late}, early={early}");

    assert_eq!(sb.rank("never_tried"), u64::MAX, "untried → top");
    sb.record("idle", 0, Duration::ZERO);
    assert_eq!(sb.rank("idle"), 0, "attempted-but-zero-time → bottom");
}

// Exact EWMA values (alpha 0.5) that a cumulative bytes/second average does not produce.
#[test]
fn scorecard_rate_is_an_ewma_of_timed_samples() {
    let mut sb = HandlerScoreboard::default();
    for (case, bytes, secs, rank) in [
        ("seeded to the first sample's rate", 2000, 2, 1000),
        ("halved by a barren sample", 0, 1, 500),
        ("and again (cumulative: 500)", 0, 1, 250),
        ("0.5 * 400 + 0.5 * 250 (cumulative: 480)", 400, 1, 325),
    ] {
        sb.record("h", bytes, Duration::from_secs(secs));
        assert_eq!(sb.rank("h"), rank, "{case}");
    }
}

// ── Decrypt units ──

// `handler` over the `len` sectors from sector `from` of an encrypted clip, through the
// decrypting reader, with the clip's sectors `dead` unreadable: the sectors still bad, and each
// failed read's first sector in the clip.
fn on_units(
    mut handler: Box<dyn SectionHandler>,
    (from, len): (u32, u64),
    dead: &[u32],
) -> (u64, Vec<u32>) {
    let fx = bd_image_sized(&[(Some(K1), 40)], 1);
    let scope = libfreemkv::keys::KeyScope::WholeDisc;
    let keys = [(Answer::Keydb, &[K1][..])];
    let keys = resolve(&fx, scope, &keys, &Calls::default()).unwrap();
    let (s, _) = fx.clip(0);
    let (mut image, mut failed) = (fx.source(), Vec::new());
    let mut disc = fn_reader(image.capacity_sectors(), |lba, count, buf: &mut [u8]| {
        let span = lba..lba + u32::from(count);
        if dead.iter().any(|d| span.contains(&(s + d))) {
            failed.push(lba - s);
            assert!(failed.len() < 100, "it does not stop reading dead sectors");
            return Err(bad_sector(lba));
        }
        image.read_sectors(lba, count, buf, false).map(drop)
    });
    let mut bad = section(u64::from(s + from), len);
    let mut reader = crate::recovery::whole_disc_decrypting_reader(
        &fx.disc,
        &mut disc,
        true,
        false,
        None,
        Some(&keys),
    )
    .unwrap();
    let t0 = Instant::now();
    let (now, mut sink) = (|| t0, RecordSink::default());
    let mut ctx = ctx_over(&mut reader, &mut sink, &now);
    handler.recover(&mut ctx, &mut bad, t0 + Duration::from_secs(30));
    drop(reader);
    drop(disc);
    (bad.total_len() / SECTOR, failed)
}

#[test]
fn a_dead_sector_costs_a_linear_sweep_one_batch() {
    for handler in [forward(fast()), reverse(fast())] {
        let name = handler.name();
        let (bad, failed) = on_units(handler, (0, 64), &[31]);
        assert_eq!((bad, failed.len()), (30, 1), "{name}: {failed:?}");
    }
}

#[test]
fn a_speed_sweep_tries_each_dead_unit_once_a_speed() {
    let (_, failed) = on_units(speed_sweep(deep()), (0, 6), &[0, 3]);
    assert_eq!(failed, [0, 0, 3, 3]);
}

// Each handler steps, primes and backs off by whole decrypt units of three sectors: a
// smaller step reads into a dead unit again.
#[test]
fn the_handlers_step_by_whole_units() {
    let (bad, _) = on_units(jump(fast()), (0, 64), &[5, 35]);
    assert_eq!(bad, 45, "the jump lands on a unit head");

    for (case, handler, span, dead, reads) in [
        (
            "primed before the dead unit",
            cache_prime(fast()),
            (4, 2),
            5,
            1,
        ),
        (
            "primed outside the dead unit",
            oscillate(fast()),
            (3, 3),
            4,
            2,
        ),
        ("a dead unit is probed once", bisect(fast()), (0, 3), 1, 1),
        ("bisect, dead 7", bisect(fast()), (0, 9), 7, 2),
        ("bisect, dead 1", bisect(fast()), (0, 9), 1, 2),
    ] {
        let (bad, failed) = on_units(handler, span, &[dead]);
        assert_eq!(failed.len(), reads, "{case}: {failed:?}");
        assert!(span != (0, 9) || bad == 3, "{case}: {bad}");
    }
}
