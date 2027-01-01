//! Pass 1, the forward sweep's producer, and its progress bar. The consumer is `sweep.rs`.

use crate::engine_halt::EngineHalt;
use libfreemkv::error::{Error, Result};
use libfreemkv::sector::SectorSource;

#[cfg(test)]
use super::LONGEST_FILL;
use super::{
    BufPool, CopyResult, FILL_ITEM_BYTES, IsoLen, MAPFILE_CREATOR, MIN_CUT_IMAGE, SendStall,
    SweepOptions, abandoned_writer_alive, classify_pass_abort, cut_if_checked, drop_names_undo,
    finish_bounded_disowning, image_state, is_damage_candidate, is_read_fault,
    iso_len_from_metadata, mapfile, names, no_image, note_teardown, output_is_regular,
    output_must_sync, outside_scope, pass_failure, patch, progress_title, read_error,
    require_full_read, saved_at_stop, section_recover, send_bounded, setup_fault,
    sleep_secs_or_halt, snap_to_sectors, stale_mapfile_removed, sweep, sweep_batch_sectors,
    sweep_queue_depth, sweep_scope, whole_disc,
};

// Minimum interval between sweep progress reports (patch's PROGRESS_TICK_MS).
const SWEEP_TICK: std::time::Duration = std::time::Duration::from_millis(250);

// A sweep's progress bar: `work_*` run 0..=100% over the pass's domain (its scope, or the
// whole disc), counting what the mapfile already held as done, so a resume starts there.
pub(super) struct SweepBar {
    // Mapfile stats at pass start: stand in for a consumer snapshot until one lands.
    pub(super) base: mapfile::MapStats,
    pub(super) done_before: u64,
    pub(super) domain: u64,
    pub(super) total_bytes: u64,
}

impl SweepBar {
    // One tick after `done` bytes of this pass's regions, `good` of them read clean.
    pub(super) fn tick(
        &self,
        main_title: Option<&libfreemkv::DiscTitle>,
        snap: Option<&sweep::ProgressSnapshot>,
        main_title_bad: u64,
        located: &libfreemkv::progress::LocatedProgress,
        done: u64,
        good: u64,
    ) -> libfreemkv::progress::PassProgress {
        let b = &self.base;
        // The snapshot lags the producer, so good never regresses below its own count.
        // Without one, done-but-not-good bytes are this pass's damage, not lost from view.
        let (good, unreadable, pending, retryable) = match snap {
            Some(s) => (
                s.stats.bytes_good.max(b.bytes_good.saturating_add(good)),
                s.stats.bytes_unreadable,
                s.stats.bytes_pending,
                s.stats.bytes_retryable,
            ),
            None => (
                b.bytes_good.saturating_add(good),
                b.bytes_unreadable,
                b.bytes_pending.saturating_sub(good),
                b.bytes_retryable.saturating_add(done.saturating_sub(good)),
            ),
        };
        libfreemkv::progress::PassProgress {
            kind: libfreemkv::progress::PassKind::Sweep,
            work_done: self.done_before.saturating_add(done).min(self.domain),
            work_total: self.domain,
            bytes_good_total: good,
            bytes_unreadable_total: unreadable,
            bytes_pending_total: pending,
            bytes_retryable_total: retryable,
            bytes_total_disc: self.total_bytes,
            disc_duration_secs: main_title.map(|t| t.duration_secs),
            bytes_bad_in_main_title: main_title_bad,
            main_title_duration_secs: main_title.map(|t| t.duration_secs),
            main_title_size_bytes: main_title.map(|t| t.size_bytes),
            located: located.clone(),
        }
    }
}

// `sweep_in` with `lib`, the libfreemkv token that follows `halt`.
#[allow(clippy::too_many_arguments)]
pub(super) fn sweep_linked(
    disc: &libfreemkv::Disc,
    reader: &mut dyn SectorSource,
    path: &std::path::Path,
    opts: &SweepOptions,
    scope: Option<Vec<(u64, u64)>>,
    halt: &EngineHalt<'_>,
    lib: &libfreemkv::Halt,
    main_title: Option<usize>,
) -> Result<CopyResult> {
    use libfreemkv::io::Pipeline;
    use sweep::{ProgressSnapshot, SweepSink, WorkItem, try_recv_progress};

    // Pre-flight decrypt gate, also enforced in `copy` but re-checked here so a
    // direct `sweep` caller can't bypass it: a decrypting sweep of an encrypted
    // disc with no usable key would write ciphertext at exit 0. No-op for `--raw`.
    crate::resolve::ensure_decryptable_with(disc, !opts.decrypt, opts.keys.as_ref())?;
    // AACS BD Pre-recorded 0.953 §3.7 Note: "PC Host shall decrypt bus-encrypted Clip AV
    // stream file". One the drive's bus map could not locate would land here still encrypted.
    if scope.is_none() {
        libfreemkv::sector::bus_removal::ensure_image_debussable(reader)?;
    }

    // A zero-capacity disc would size the read domain at 0 and write a 0-byte
    // ISO reported as complete; `image_read_sectors` turns it into an
    // `Error::EmptyImage` before the output is created.
    let total_bytes = disc.image_read_sectors()? as u64 * 2048;
    // Decrypt-aware read (`--raw`: pass-through); AACS reads widen onto each content
    // file's unit grid inside it. Bad sectors = physical read failure, not decrypt.
    // Names stay as read; an ISO renames once, after its last pass.
    let mut reader = whole_disc::whole_disc_decrypting_reader(
        disc,
        reader,
        opts.decrypt,
        false,
        halt.is_wired().then_some(lib),
        opts.keys.as_ref(),
    )
    .map_err(|e| setup_fault(e, halt))?;
    let reader = &mut reader;

    // Mapfile: load if resuming, else wipe + recreate.
    let mapfile_path = disc.mapfile_for(path);
    // A map of another size is not resumed, here as in copy()'s dispatch: one too small abandons
    // the tail, one too large reads past capacity. With no map there is nothing to resume: an
    // image there is replaced, not written over.
    let mut resume = opts.resume && mapfile_path.try_exists().map_err(Error::from)?;
    // Whether the drive's disc may be recorded as the image's.
    let mut proven = true;
    // Whether bytes past the disc's end may go now: the image was shown to be of this disc, or
    // its map claims nothing read.
    let mut may_cut = true;
    // Not shown: they go once this pass has written into the image.
    let mut cut_after = false;
    if resume {
        match mapfile::Mapfile::load(&mapfile_path) {
            Ok(mut existing) => {
                // Identity first, crucially BEFORE `stamp_identity` below: that stamps
                // the current job's identity onto the mapfile, so checking after never fires.
                if let Err(e) = mapfile::check_mapfile_identity(&existing, disc, opts.keys.as_ref())
                {
                    // Another disc's map over a missing/empty image guards no data (a consumer
                    // deleted the ISO after muxing it): drop it and start fresh.
                    if !no_image(path)? {
                        return Err(Error::from(e));
                    }
                    tracing::info!(
                        "sweep: another disc's mapfile has no image; forcing fresh sweep"
                    );
                    resume = false;
                } else if existing.is_raw().is_some_and(|raw| raw == opts.decrypt) {
                    // Raw and decrypted sectors must never share one image.
                    tracing::warn!("sweep: image is in the other raw/decrypt mode; overwriting it");
                    resume = false;
                } else if existing.total_size() != total_bytes {
                    tracing::info!(
                        "sweep: mapfile total_size {} != disc {}; forcing fresh sweep",
                        existing.total_size(),
                        total_bytes,
                    );
                    resume = false;
                } else {
                    // The map claims progress the image no longer holds. The producer only re-reads
                    // NonTried, so the lost part becomes NonTried; with less than MIN_CUT_IMAGE left,
                    // start over.
                    let total = existing.total_size();
                    let image = image_state(path, total)?;
                    let claims_progress = existing.stats().bytes_nontried != total;
                    // Before anything is written, and before a cut image is grown back. A sweep
                    // with nothing to read has no read that would end on a UNIT ATTENTION.
                    if claims_progress {
                        // What this pass reads, which may reach past the map's own scope.
                        let unread = existing.ranges_with(&[mapfile::SectorStatus::NonTried]);
                        let unread = match sweep_scope(&existing, scope.as_deref()) {
                            Some(s) => mapfile::intersect(&unread, &s),
                            None => unread,
                        };
                        let reads = image.is_short() || !unread.is_empty();
                        let check =
                            patch::refuse_another_disc(path, &existing, reader, halt, reads)?;
                        proven = check != patch::DiscCheck::Open;
                        may_cut = check == patch::DiscCheck::Same;
                        cut_after = reads && !may_cut;
                    }
                    if image.is_short() && claims_progress {
                        let kept = image.len / 2048 * 2048;
                        if kept < MIN_CUT_IMAGE {
                            tracing::info!(
                                "sweep: mapfile claims prior progress but the ISO is {} of {total} bytes; forcing fresh sweep",
                                image.len,
                            );
                            resume = false;
                            proven = true;
                        } else {
                            tracing::warn!(
                                kept,
                                total,
                                "sweep: the image was cut; reading its lost part again"
                            );
                            // Saved before the image grows back, so a crash or a failed resize
                            // never leaves the lost part called read.
                            existing
                                .record(kept, total - kept, mapfile::SectorStatus::NonTried)
                                .map_err(Error::from)?;
                            existing.flush().map_err(Error::from)?;
                            std::fs::OpenOptions::new()
                                .write(true)
                                .open(path)
                                .and_then(|f| f.set_len(total))
                                .map_err(Error::from)?;
                        }
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                // Mapfile exists but is corrupt/unparseable. resume=true would hand
                // garbage to open_or_create and mis-track progress; downgrade so the
                // `!resume` path below drops it and the rip restarts clean.
                tracing::info!(
                    "sweep: mapfile at {} is corrupt/unparseable; forcing fresh sweep",
                    mapfile_path.display(),
                );
                resume = false;
            }
            // EIO/EACCES/ESTALE say nothing about the contents: a fresh sweep would
            // delete a good mapfile and truncate the ISO, so surface them.
            Err(e) => return Err(Error::from(e)),
        }
    }
    let existing_len = match iso_len_from_metadata(std::fs::metadata(path))? {
        IsoLen::Missing => None,
        IsoLen::Len(n) => Some(n),
    };
    // Opened before its map is replaced, not yet emptied: an image that cannot be written keeps
    // its map. The handle is kept, as a pipe or device is opened only once.
    let mut opened = match (resume, existing_len) {
        (false, Some(_)) => Some(
            std::fs::OpenOptions::new()
                .write(true)
                .open(path)
                .map_err(Error::from)?,
        ),
        _ => None,
    };
    // A Stop already asked for replaces nothing. With no image or map to lose the pass goes on
    // and leaves an empty map to resume.
    if !resume && halt.is_cancelled() {
        let replaces = existing_len.is_some_and(|n| n > 0)
            || mapfile_path.try_exists().map_err(Error::from)?;
        if replaces {
            let pending: u64 = match &scope {
                Some(s) => {
                    let s = mapfile::merge_byte_ranges(&mut s.clone());
                    let within = mapfile::intersect(&s, &[(0, total_bytes)]);
                    within.iter().map(|r| r.1).sum()
                }
                None => total_bytes,
            };
            return Ok(CopyResult::new(total_bytes, 0, 0, pending, 0, true));
        }
    }
    let skip = if resume {
        // An interrupted rename is settled before this pass reads around it.
        names::settle_before_pass(path)
    } else {
        Vec::new()
    };
    // Data at the output that this pass replaces. When in doubt, there is some.
    let replaces_image = !resume && !no_image(path).unwrap_or(false);
    // A fresh sweep never loads the old map, whose ranges would pass for read on the new image:
    // `create` replaces the file in one step under the commit lock, or fails and leaves it.
    let mut map = if resume {
        mapfile::Mapfile::open_or_create(&mapfile_path, total_bytes, MAPFILE_CREATOR)
            .map_err(Error::from)?
    } else {
        let create = || mapfile::Mapfile::create(&mapfile_path, total_bytes, MAPFILE_CREATOR);
        match create() {
            // A full volume: the image to be replaced makes room, then its map and undo. The image
            // first, as one left without its map passes for a whole one.
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
                ) =>
            {
                // An abandoned writer still holds the image: removing it frees nothing, so both stay.
                if abandoned_writer_alive(&mapfile_path) {
                    return Err(Error::from(e));
                }
                if let Some(f) = &opened
                    && output_is_regular(f.metadata())
                {
                    if replaces_image {
                        halt.image_replaced();
                    }
                    f.set_len(0).map_err(Error::from)?;
                }
                stale_mapfile_removed(std::fs::remove_file(&mapfile_path))?;
                drop_names_undo(path);
                create()
            }
            made => made,
        }
        .map_err(Error::from)?
    };
    // The undo describes the image this pass replaces: its statuses must not reach the new map.
    if !resume {
        drop_names_undo(path);
    }
    if replaces_image {
        halt.image_replaced();
    }

    // The disc's identity for a later resume (KU §4.1): its hash and VID fingerprint only,
    // never a key byte or a raw VID (J6).
    // Only a disc proven the image's, or one starting it: a later resume stamps the rest.
    if proven {
        mapfile::stamp_identity(&mut map, disc, opts.keys.as_ref());
    }
    map.set_raw(!opts.decrypt);

    // Asked before the image is emptied: a writer an earlier run abandoned that is gone by now
    // cannot write into it, while one still alive may at any moment, so the pass never trusts
    // the image to read zero.
    let late_writer = abandoned_writer_alive(&mapfile_path);
    // A resume opens the image as it is; any other pass empties and pre-sizes it. `must_sync` MUST
    // come from the open handle: a failed `metadata(path)` would pass for a pipe. `fresh`: a regular
    // image this pass emptied, so it reads zero until written.
    let (file, must_sync, fresh) = if resume && existing_len.is_some_and(|len| len > 0) {
        if late_writer {
            tracing::warn!(
                target: "freemkv::disc",
                phase = "late_writer",
                "an abandoned writer still holds this image; a late write from it could overwrite recovered data"
            );
        }
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .map_err(Error::from)?;
        let must_sync = output_must_sync(f.metadata());
        cut_if_checked(path, &image_state(path, total_bytes)?, may_cut)?;
        (f, must_sync, false)
    } else {
        // Leave the abandoned writer its old file: this pass gets a new one that its open
        // handle cannot reach. (Windows cannot unlink an open file.)
        if late_writer && cfg!(unix) && std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file()) {
            match std::fs::remove_file(path) {
                // The handle held is of the file just unlinked.
                Ok(()) => opened = None,
                Err(e) => tracing::warn!(
                    target: "freemkv::disc",
                    phase = "late_writer",
                    error = %e,
                    "could not replace the image an abandoned writer still holds"
                ),
            }
        } else if late_writer && existing_len.is_some() {
            tracing::warn!(
                target: "freemkv::disc",
                phase = "late_writer",
                "an abandoned writer still holds this image and it is not replaced; a late write from it could overwrite new data"
            );
        }
        let f = match opened.take() {
            Some(f) => f,
            None => std::fs::File::create(path).map_err(Error::from)?,
        };
        let reg = output_is_regular(f.metadata());
        if reg {
            // To zero first: what the old image held must not survive.
            f.set_len(0).map_err(Error::from)?;
            f.set_len(total_bytes).map_err(Error::from)?;
        }
        let must_sync = output_must_sync(f.metadata());
        (f, must_sync, reg && !late_writer)
    };
    // Wrap the raw `File` in our bounded-cache `WritebackFile` (drains dirty
    // pages continuously instead of bursting; see `libfreemkv::io`). It moves
    // into the consumer thread.
    let file = libfreemkv::io::WritebackFile::new(file).map_err(Error::from)?;
    let batch: u16 = sweep_batch_sectors(opts.batch_sectors, opts.skip_on_error, disc.format);

    // A scoped sweep reads only its scope (plus any earlier staging's); a whole-disc
    // sweep over a scoped mapfile fills the rest (the gate above passed). A scoped pass
    // resuming a whole-disc map with progress reads its scope but leaves the map whole.
    let resumes_whole =
        resume && map.scope().is_none() && map.stats().bytes_nontried != map.total_size();
    let pass_scope = sweep_scope(&map, scope.as_deref());
    if !resumes_whole {
        match &pass_scope {
            Some(s) => map.set_scope(s.clone()),
            None => map.clear_scope(),
        }
    }
    let outside = outside_scope(&map, pass_scope.as_deref());
    // The file holds these runs already; only the scope is newer. A Stop with a hung output
    // reports the saved counts, which must be of this pass's scope.
    map.note_saved();

    // Pre-compute NonTried regions before handing the mapfile to the consumer
    // thread. Producer processes them in order; consumer mutates the mapfile
    // per work-item. Regions left NonTrimmed/Unreadable are the patch pass's job.
    let mut regions: Vec<(u64, u64)> = map.ranges_with(&[mapfile::SectorStatus::NonTried]);
    if let Some(scope) = &pass_scope {
        regions = mapfile::intersect(&regions, scope);
    }
    regions = mapfile::subtract(&regions, &skip);
    let domain = match &pass_scope {
        Some(scope) => mapfile::intersect(&[(0, total_bytes)], scope)
            .iter()
            .map(|r| r.1)
            .sum(),
        None => total_bytes,
    };
    let todo: u64 = regions.iter().map(|&(p, n)| snap_to_sectors(p, n).1).sum();
    let bar = SweepBar {
        base: map.stats().less(&outside),
        done_before: domain.saturating_sub(todo),
        domain,
        total_bytes,
    };
    // The drilldown starts from the damage already recorded, not empty.
    let prior_damage = map.ranges_with(&mapfile::damage_sector_statuses());

    // Spawn the consumer (owns WritebackFile + Mapfile; producer keeps reader/halt).
    // `map_disown` is taken BEFORE `map` moves into the sink: it's the only way left
    // to stop an abandoned consumer writing a stale mapfile over a resumed pass.
    let map_disown = map.disown_handle();
    let (mut sink, prog_rx) = SweepSink::new(file, map, must_sync);
    if fresh {
        sink.image_is_fresh();
    }
    sink.stop_on(lib.clone());
    let depth = sweep_queue_depth(batch as usize * 2048);
    // Enough spares for every queued batch plus the two in hand; more are dropped.
    let pool = BufPool::new(depth + 2, batch as usize * 2048);
    sink.recycle_into(pool.returner());
    let pipe: Pipeline<WorkItem, sweep::ConsumerSummary> =
        Pipeline::spawn_named("freemkv-sweep-consumer", depth, sink)?;

    // Halt token for `send_bounded` below: the op's; with none wired, a never-cancelled
    // token keeps SEND_DEADLINE as the only bound.
    let send_halt = lib.clone();
    // A stats request the full queue refused: the next hand-off takes it along.
    let stats_owed = std::cell::Cell::new(false);
    // One hand-off; `Err` ends the read loop (see `SendStall::pass_error`). Owed stats go first:
    // where the queue is still full, this hand-off waits for the writer anyway.
    let send = |item: WorkItem| -> std::result::Result<(), Option<Error>> {
        if stats_owed.get() && !send_halt.is_cancelled() {
            send_bounded(&pipe, WorkItem::StatsRequest, &send_halt)
                .map_err(SendStall::pass_error)?;
            stats_owed.set(false);
        }
        send_bounded(&pipe, item, &send_halt).map_err(SendStall::pass_error)
    };

    // The batch being read. A good one moves to the consumer whole (no copy) and the pool
    // hands back a written buffer for the next read; a failed read keeps this one.
    let mut buf = pool.take();
    // POSITION: how far the producer's cursor has advanced, good bytes and
    // zero-filled damage alike. Drives `work_done` and the pending remainder.
    let mut bytes_done = 0u64;
    // RECOVERY: bytes that came off the platter and were sent to the consumer
    // as `Good`. Never advanced by a skip or a gap fill, so it can be shown to
    // a user as "recovered" without lying. See the progress tick below.
    let mut bytes_good_done = 0u64;
    let mut halt_requested = false;
    let copy_t0 = std::time::Instant::now();
    tracing::info!(
        target: "freemkv::scan",
        phase = "sweep",
        total_bytes,
        skip_on_error = opts.skip_on_error,
        resume,
        "begin"
    );
    let mut iter_count: u64 = 0;
    let mut read_ok_count: u64 = 0;
    let mut read_err_count: u64 = 0;
    let mut last_log_iter: u64 = 0;
    // Sweep heartbeat: fire every 5s OR every 100 iterations, whichever
    // comes first, so a slow-but-alive sweep on a marginal disc keeps
    // emitting "no silent hang" liveness even between the 100-iter marks.
    let mut last_log_time = std::time::Instant::now();
    let mut read_ctx = read_error::ReadCtx::for_sweep(batch);
    let mut cached_snapshot: Option<ProgressSnapshot> = None;
    let main_title = progress_title(disc, main_title);
    // Derived from `cached_snapshot.bad_ranges` + the main title only, changing
    // exactly when a new snapshot lands — not once per batch. The old per-iteration
    // recompute ran `bytes_bad_in_title` (O(ranges x extents)) up to 1.6M times/rip.
    let (mut cached_main_title_bad, mut cached_located) =
        patch::title_damage(main_title, &prior_damage, pass_scope.as_deref());
    let mut last_tick: Option<std::time::Instant> = None;
    // A tick the throttle skipped: reported once the pass completes, so its bar ends at 100%.
    let mut tick_owed = false;
    let mut producer_err: Option<Error> = None;

    tracing::trace!(
        target: "freemkv::disc",
        phase = "copy_start",
        total_bytes,
        batch,
        skip_on_error = opts.skip_on_error,
        regions = regions.len(),
        "sweep entered (producer/consumer)"
    );

    // Request the drive's max read speed up front — removes riplock. BD/UHD get
    // speed from drive unlock/init, but DVD skips that path, so without this SET CD
    // SPEED a DVD sweeps riplocked. The damage branch below also re-asserts it later.
    reader.set_speed(section_recover::SPEED_MAX_KBS);

    // The reader's running count of units it could not decrypt, as last sent on.
    let mut blanked_seen = reader.blanked_units();

    'outer: for (region_pos, region_size) in regions {
        // Snap to whole sectors before the range becomes a cursor: mapfile ranges
        // are BYTE ranges (ddrescue `-b 512` interop), and an unaligned offset
        // truncates to the wrong LBA and records shifted payload as Finished.
        let (region_pos, region_size) = snap_to_sectors(region_pos, region_size);
        let region_end = region_pos + region_size;
        let mut pos = region_pos;
        tracing::trace!(
            target: "freemkv::disc",
            phase = "region_enter",
            region_pos,
            region_size,
            region_end,
            "entering NonTried region"
        );

        while pos < region_end {
            if halt.is_cancelled() {
                halt_requested = true;
                break 'outer;
            }

            // Inner block ends snap back onto the file's unit grid, so a bad unit fails one block.
            let mut block_bytes = (region_end - pos).min(batch as u64 * 2048);
            if pos + block_bytes < region_end {
                let end = reader.unit_block_end(pos / 2048, (pos + block_bytes) / 2048);
                block_bytes = end * 2048 - pos;
            }
            let block_lba = (pos / 2048) as u32;
            let block_count = (block_bytes / 2048) as u16;
            let recovery = !opts.skip_on_error;

            // `require_full_read`, not a bare `Ok(_)`: `buf` is reused each iteration,
            // so a short transfer would put the PREVIOUS block's tail into `Good` and
            // write it as recovered data. Routed into the Err arms instead.
            let read_result = require_full_read(
                reader.read_sectors(
                    block_lba,
                    block_count,
                    &mut buf[..block_bytes as usize],
                    recovery,
                ),
                block_bytes as usize,
                block_lba,
            );

            match read_result {
                Ok(_) => {
                    read_ok_count += 1;
                    // `ReadCtx` owns the damage zone (its exit resets the jump multiplier too); the
                    // drive speed follows it.
                    let was_in_zone = read_ctx.in_damage_zone;
                    read_ctx.on_success();
                    if was_in_zone && !read_ctx.in_damage_zone {
                        reader.set_speed(section_recover::SPEED_MAX_KBS);
                        tracing::debug!(
                            target: "freemkv::disc",
                            phase = "damage_exit",
                            lba = block_lba,
                            "Exited damage zone; restoring max read speed"
                        );
                    }
                    // on_success() above reset bridge_degradation_count. The plaintext read
                    // buffer moves on, cut to the block; the next read gets a recycled one
                    // (stale bytes, which `require_full_read` never lets out).
                    let mut send_buf = std::mem::replace(&mut buf, pool.take());
                    send_buf.truncate(block_bytes as usize);
                    let blanked = reader.blanked_units();
                    let units = blanked.saturating_sub(blanked_seen);
                    blanked_seen = blanked;
                    if units > 0
                        && let Err(e) = send(WorkItem::Blanked { units })
                    {
                        (halt_requested, producer_err) = (e.is_none(), e);
                        break 'outer;
                    }
                    if let Err(e) = send(WorkItem::Good { pos, buf: send_buf }) {
                        (halt_requested, producer_err) = (e.is_none(), e);
                        break 'outer;
                    }
                    bytes_good_done = bytes_good_done.saturating_add(block_bytes);
                    bytes_done = bytes_done.saturating_add(block_bytes);
                    pos += block_bytes;
                }
                // A Stop that landed mid-read (the drive's LD3 `Halted`): the pass ends
                // halted and the block stays NonTried, never zero-filled as damage.
                Err(Error::Halted) => {
                    halt_requested = true;
                    break 'outer;
                }
                // Not skipping, or not disc damage (e.g. a decrypt refusal): abort
                // with the real cause rather than zero-filling it as NonTrimmed.
                Err(err) if !opts.skip_on_error || !is_damage_candidate(&err) => {
                    producer_err = Some(classify_pass_abort(err, block_lba));
                    break 'outer;
                }
                Err(err) => {
                    read_err_count += 1;
                    let was_in_zone = read_ctx.in_damage_zone;
                    let action = read_error::handle_read_error(&err, &mut read_ctx);

                    match action {
                        read_error::ReadAction::Retry { pause_secs } => {
                            if sleep_secs_or_halt(pause_secs, halt) {
                                halt_requested = true;
                                break 'outer;
                            }
                        }
                        read_error::ReadAction::SkipBlock { pause_secs } => {
                            let fill = WorkItem::SkipFill {
                                pos,
                                len: block_bytes,
                            };
                            if let Err(e) = send(fill) {
                                (halt_requested, producer_err) = (e.is_none(), e);
                                break 'outer;
                            }
                            bytes_done = bytes_done.saturating_add(block_bytes);
                            if sleep_secs_or_halt(pause_secs, halt) {
                                halt_requested = true;
                                break 'outer;
                            }
                            pos += block_bytes;
                        }
                        read_error::ReadAction::JumpAhead {
                            sectors,
                            pause_secs,
                        } => {
                            let fill = WorkItem::SkipFill {
                                pos,
                                len: block_bytes,
                            };
                            if let Err(e) = send(fill) {
                                (halt_requested, producer_err) = (e.is_none(), e);
                                break 'outer;
                            }
                            bytes_done = bytes_done.saturating_add(block_bytes);

                            // Every Pass-1 jump follows the error that entered the zone.
                            if !was_in_zone {
                                reader.set_speed(0x0000);
                                tracing::debug!(
                                    target: "freemkv::disc",
                                    phase = "damage_enter",
                                    lba = block_lba,
                                    "Entered damage zone; dropping to minimum read speed"
                                );
                            }

                            // Saturating throughout: read_error computes sector count
                            // with saturating_mul as "defence in depth"; honor the same
                            // guarantee here so a pathological jump distance can't wrap.
                            let jump_pos = pos
                                .saturating_add(block_bytes)
                                .saturating_add(sectors.saturating_mul(2048))
                                .min(region_end);
                            let gap_start = pos + block_bytes;
                            let gap_bytes = jump_pos.saturating_sub(gap_start);
                            let mut at = gap_start;
                            while at < jump_pos {
                                let len = (jump_pos - at).min(FILL_ITEM_BYTES);
                                #[cfg(test)]
                                LONGEST_FILL.with(|m| m.set(m.get().max(len)));
                                if let Err(e) = send(WorkItem::SkipFill { pos: at, len }) {
                                    (halt_requested, producer_err) = (e.is_none(), e);
                                    break 'outer;
                                }
                                bytes_done = bytes_done.saturating_add(len);
                                at += len;
                            }
                            tracing::warn!(
                                target: "freemkv::disc",
                                phase = "damage_jump",
                                from_lba = block_lba,
                                to_lba = (jump_pos / 2048) as u32,
                                jump_mb = gap_bytes / 1_048_576,
                                "damage-jump"
                            );
                            pos = jump_pos;
                            if sleep_secs_or_halt(pause_secs, halt) {
                                halt_requested = true;
                                break 'outer;
                            }
                        }
                        read_error::ReadAction::AbortPass => {
                            producer_err = Some(classify_pass_abort(err, block_lba));
                            break 'outer;
                        }
                    }
                }
            }

            iter_count += 1;

            // Drain any consumer-side stats snapshot.
            // A snapshot without ranges means the damage is unchanged: keep what was derived.
            if let Some(mut snap) = try_recv_progress(&prog_rx) {
                if let Some(ranges) = &snap.bad_ranges {
                    (cached_main_title_bad, cached_located) =
                        patch::title_damage(main_title, ranges, pass_scope.as_deref());
                }
                snap.stats = snap.stats.less(&outside);
                cached_snapshot = Some(snap);
            }

            // Heartbeat: this gate, its counters and the LBA below are DIAGNOSTIC-ONLY, and
            // carry eight mutants no test here can kill.
            let time_due = last_log_time.elapsed() >= std::time::Duration::from_secs(5);
            if iter_count - last_log_iter >= 100 || time_due {
                last_log_iter = iter_count;
                last_log_time = std::time::Instant::now();
                // Promoted trace -> debug ("no silent hangs"): the heartbeat must be
                // visible at the standard debug level, not only the trace firehose.
                let lba = (pos / 2048) as u32;
                if let Some(ref snap) = cached_snapshot {
                    tracing::debug!(
                        target: "freemkv::disc",
                        phase = "iter_progress",
                        iter_count,
                        read_ok_count,
                        read_err_count,
                        lba,
                        pos,
                        region_end,
                        bytes_good = snap.stats.bytes_good,
                        bytes_pending = snap.stats.bytes_pending,
                        copy_elapsed_ms = copy_t0.elapsed().as_millis() as u64,
                        "sweep inner iter"
                    );
                } else {
                    tracing::debug!(
                        target: "freemkv::disc",
                        phase = "iter_progress",
                        iter_count,
                        read_ok_count,
                        read_err_count,
                        lba,
                        pos,
                        region_end,
                        copy_elapsed_ms = copy_t0.elapsed().as_millis() as u64,
                        "sweep inner iter"
                    );
                }
                // Never waits here: a request the full queue refuses goes with the next hand-off.
                stats_owed.set(pipe.try_send(WorkItem::StatsRequest).is_err());
            }

            if let Some(reporter) = opts.progress {
                tick_owed = last_tick.is_some_and(|t| t.elapsed() < SWEEP_TICK);
                if !tick_owed {
                    last_tick = Some(std::time::Instant::now());
                    let pp = bar.tick(
                        main_title,
                        cached_snapshot.as_ref(),
                        cached_main_title_bad,
                        &cached_located,
                        bytes_done,
                        bytes_good_done,
                    );
                    // The report point is a stop check: a front end stops from its events.
                    reporter.event(&libfreemkv::Event::Pass(&pp));
                    if halt.is_cancelled() {
                        halt_requested = true;
                        break 'outer;
                    }
                }
            }
        }
    }

    // Leave the drive as fast as the pass found it, however the loop ended (a dead bus takes
    // no command).
    if read_ctx.in_damage_zone
        && !producer_err
            .as_ref()
            .is_some_and(|e| e.is_scsi_transport_failure())
    {
        reader.set_speed(section_recover::SPEED_MAX_KBS);
    }

    // A Stop during a read that then fails ends the pass as a Stop, as in the patch loop: the block
    // stays NonTried. Any other error (a refusal, a dead consumer) keeps its own.
    if halt.is_cancelled()
        && let Some(e) = producer_err.take_if(|e| is_read_fault(e))
    {
        tracing::warn!(target: "freemkv::disc", error = %e, "sweep: stopped as a read failed");
        halt_requested = true;
    }

    if tick_owed
        && !halt_requested
        && producer_err.is_none()
        && let Some(reporter) = opts.progress
    {
        let pp = bar.tick(
            main_title,
            cached_snapshot.as_ref(),
            cached_main_title_bad,
            &cached_located,
            bytes_done,
            bytes_good_done,
        );
        reporter.event(&libfreemkv::Event::Pass(&pp));
    }

    // Producer is done; let the consumer drain and run close() (writeback, fsync,
    // mapfile.flush). Bounded by the SAME halt the sends above use — a plain
    // `Pipeline::finish` would re-block on the stalled consumer, so Stop never returns.
    let consumer_failed = pipe.consumer_failed();
    let summary = finish_bounded_disowning(pipe, &send_halt, &map_disown);
    let saved = note_teardown(&summary, &map_disown, halt);

    // The producer's error wins, unless the consumer's apply failed first: then its write
    // error is the cause (see `pass_failure`).
    if let Some(e) = producer_err {
        // Producer error is returned, dropping the consumer's result — but do NOT
        // let a consumer close() failure vanish silently: it's the only signal the
        // mapfile on disk is untrustworthy. Log it, mirroring `patch.finish.dropped`.
        if let Err(close_err) = &summary {
            tracing::warn!(
                target: "freemkv::disc",
                phase = "sweep.finish.dropped",
                read_error = %e,
                close_error = %close_err,
                "sweep: consumer close failed while the pass was already failing — the mapfile on disk may be incomplete"
            );
        }
        return Err(pass_failure(e, summary, consumer_failed));
    }
    let summary = match saved_at_stop(&summary, &send_halt, saved) {
        Some(stats) => sweep::ConsumerSummary {
            stats,
            cut_short: true,
        },
        None => summary?,
    };
    // A Stop after the last read can still have left queued batches unwritten.
    halt_requested |= summary.cut_short;
    // The image holds the whole pass either way: a cut that fails does not fail it.
    if cut_after && !halt_requested && bytes_good_done > 0 {
        let cut = image_state(path, total_bytes).and_then(|i| cut_if_checked(path, &i, true));
        if let Err(e) = cut {
            tracing::warn!(target: "freemkv::disc", error = %e, "the image's excess could not be cut");
        }
    }

    let stats = summary.stats.less(&outside);
    halt.note_retryable(stats.bytes_retryable);
    tracing::debug!(
        target: "freemkv::disc",
        phase = "sweep_done",
        iter_count,
        read_ok_count,
        read_err_count,
        bytes_good = stats.bytes_good,
        bytes_pending = stats.bytes_pending,
        halted = halt_requested,
        copy_elapsed_ms = copy_t0.elapsed().as_millis() as u64,
        "sweep returning"
    );

    // End-of-pass diagnostic: one INFO line per sweep letting a post-mortem
    // analyst see disc/drive damage at a glance without grepping the per-error
    // WARN log. Counters come from `ReadCtx`'s accumulated state.
    let pass_sum = read_ctx.pass_summary();
    tracing::info!(
        target: "freemkv::disc",
        phase = "pass1_summary",
        total_reads_ok = pass_sum.total_reads_ok,
        total_errors = pass_sum.total_errors,
        zones_entered = pass_sum.zones_entered,
        jumps_taken = pass_sum.jumps_taken,
        long_pause_escalations = pass_sum.long_pause_escalations,
        marginal_recovered = pass_sum.marginal_recovered,
        bytes_good = stats.bytes_good,
        bytes_pending = stats.bytes_pending,
        copy_elapsed_ms = copy_t0.elapsed().as_millis() as u64,
        "Pass 1 complete"
    );
    let mut result = CopyResult::new(
        total_bytes,
        stats.bytes_good,
        stats.bytes_unreadable,
        stats.bytes_pending,
        0,
        halt_requested,
    );
    result.complete &= halt.blanked() == 0;
    Ok(result)
}
