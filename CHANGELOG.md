# Changelog

All notable changes to `freemkv-engine` are documented here. The format is
based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/), and the
project follows semantic versioning.

## [1.9.0] — UNRELEASED

### Added

- **The engine now holds what the crate `libfreemkv` held: scanning, keys, reading, decryption and conversion.** Everything that `libfreemkv` offered is here under the same names and with the same error codes, so write `freemkv_engine::` where you had `libfreemkv::`. The formats and the drive are crates of their own (`freemkv-drive`, `freemkv-css`, `freemkv-aacs`, `freemkv-udf`, `freemkv-menus`, `freemkv-titles`, `freemkv-packetizer`, `freemkv-mpeg`, `freemkv-mkv`, `freemkv-mp4`), and your `[patch.crates-io]` block needs a line for each; see `USING_THE_ENGINE.md`.
- Feature `keyproof`: `aacs::content::unit_key_opens`, a one-bit key check that never returns plaintext. Off by default.
- `open_scan_from`: opens and scans a drive with the configured key sources. When a disc needs a host certificate, the scan asks them in order, one after the other, and the online key service can supply one. `KeyParamsData::sources` builds the list.
- The library types the engine's own API uses can be imported from the engine: `DiscSession`, `SectorSource`, `ScannedTitle`, `KeySource`, `KeySourceFactory`, `KeyRing`, `KeyScope`, `DecryptStatus`, `DeviceTarget`, `DriveCredentials`, `Liveness`, `MuxOutcome`, `ExtractResult`, `Events`, `Error`, `DecryptedNames`, `PassProgress` and `ResolutionTrace`.
- Feature `test-util` with the module `test_api`: the single recovery steps and decision rules, for tests.

### Changed

- **A run takes the drive's host certificates from the same key sources as its keys, in the same order.** They came from the keydb in `KeyParamsData::cert_keydb`, also for a request that asks only the online service. That field is no longer read.
- A keydb is read for host certificates only when a drive's scan needs one, no longer before every drive scan.
- `KeySource`, `ResolveCtx` and `UnitKeyResolution` are those of `freemkv_keysources::source`. A source of your own returns `freemkv_keysources::Error`; the error codes a run reports are the same.
- `USING_THE_ENGINE.md` is rewritten around `Plan`, `run` and `run_with`, which is how the freemkv programs use the engine.
- The engine builds with a libfreemkv whose file-system calls return an error type of their own, and whose `ContentFormat` may gain formats. A title of a format it does not know is timed like a DVD where its size or length is missing.
- **The key trace tells when a disc that the keydb does not list lacks only its Volume ID.** The keydb can open such a disc with its processing and device keys. The step is then `NoEntry`, `NoVid` with the outcome `MissingVid`; `NoEntry` alone still means that the keydb has nothing for the disc.

### Removed

- Functions that came with `libfreemkv` and that nothing calls: `Disc::read_aacs_inputs`, `Disc::sort_titles_by_main_feature` (use `titles::sort_main_feature`), `DiscSession::disc_mut`, `KeyRing::proof_cache`, `aacs::variant_error_code`, `aacs::mkb_class_error_code` and the type `DecodeSampleSet`.
- `map_episodes` and `align_disc_offset`. The app stopped using them: it numbers episodes in disc order from the first episode you give (`numbered_episode_names`), not from runtimes.
- `remux_iso_staged`. The app stages and delivers library remuxes itself.
- `won_source`, `KeyStatus`, `Outcome::is_perfect`, `mux_options_batched`, `DEFAULT_MUX_BATCH_SECTORS`, `pass_exit`, `PassExit`, `Mapfile::next_with` and `MapStats::main_lost_ms` (always 0). Nothing used them. `measured_scope_bad`, `lost_ms_in_title`, `OpenedImage::input_options`, `StreamChoice::unmatched_everywhere` and `Mapfile::clear_scope` are internal now.
- The single recovery steps, which no front end calls: `copy`, `sweep`, `patch`, `multipass_rip`, their `_with`, `_scoped` and `_staged` forms and their option types, `remux_iso_with`, `decide_title`, `TitleAction`, `loss_aborts`, `should_abort_for_loss`, `abort_lost_bytes` and `EngineOutcome`. Use `run` or `run_with`; tests find them in `test_api`, behind the feature `test-util`.
- `recover_to_iso`, `extract_tree`, `extract_tree_with`, `open_scan_with`, `mux_image_titles_with`, `verify_mkv`, `ReaderHost`, `EngineHalt`, and `RipMode` with `Job::mode` and `Job::with_mode`. `run_with` does the work of the first three, `open_scan_from` that of `open_scan_with`. `Plan::multipass` chooses a recovery over passes.

### Fixed

- A folder run (`Output::Tree`, `extract_tree`, `extract_tree_with`) reports its progress: `Sink::progress` with pass `"extract"`, and the raw passes as `Event::Pass`. It reported nothing until it ended.
- One mistyped audio language no longer drops the others when the main title is picked; the mistyped one is logged.
- A request for Norwegian or Chinese also takes tracks tagged Bokmål, Nynorsk, Mandarin or Cantonese when none has the exact code, and the other way round.
- Tracks tagged with the withdrawn codes `scr` (Croatian), `scc` (Serbian) and `mol` (Romanian) match their language.
- `OFFSEASON_3` and similar labels are no longer read as a TV season.
- A film whose title ends like a season ("Open Season 2") is looked up under its whole title and stays a film.
- TMDB: in an all-capitals disc label, a match found by dropping short words is a guess for review, no longer a confident match.
- The log line for a rejected TMDB key no longer names one app's settings page.
- Long episode names keep their file extension and episode number.
- Titles without Latin letters no longer share one `untitled` library path: the TMDB id, or for films the file's name, tells them apart. Such episode names are left out instead of shown as `untitled`.
- Windows device names (`Con`, `Nul`, `Com1`) get an underscore in library names.
- Episode suggestions are faster on discs with hundreds of long playlists.
- A staged MKV rip over a partly copied whole-disc image is reported complete once everything it needs is read. The part of the disc it does not need no longer counts as pending or as damage.
- A fresh rip that lost the drive before it had replaced an earlier image starts fresh again on the retry, instead of resuming the old image and reporting it as the new rip.
- Playback loss above the allowed seconds stops a multi-title rip even when another selected title's loss cannot be timed.
- A rip refused because its damage record could not be read or saved is rated Serious, not Clean.
- A missing decryption key found in a retry pass fails the rip with its own error (E7022, E7032) under `OnPatchFailure::Finish` too, and the sectors stay retryable instead of being written off as damage.
- A Stop pressed just before a retry pass starts reading ends the rip as stopped, with the counts of the finished passes, not as a failed pass.
- `resume_sweep: Some(false)` is honoured with `max_passes: 0`: the disc is read again.
- **A disc taken out while it is copied ends the pass with the rest still to read.** It was recorded as damage, up to the end of the disc. A changed or missing disc is reported as E4000, not as a dirty disc (E6000), and a retry pass stops when the drive says the disc may have been changed.
- **Copying a damaged disc again after its ISO was deleted or cut short reads the missing part again.** It returned at once with no image, refused every time, or read everything again.
- **A copy whose mapfile cannot be examined (a flaky network share) fails** instead of deleting the mapfile and emptying the image. A resume that finds no mapfile starts fresh.
- **`ensure_titles_staged` also refuses (E6022) a title with sectors never read in a whole-disc image**, which would mux zeros.
- Resuming over an image longer than the disc cuts it to the disc's size; the old data past the end stayed in the finished image.
- `patch` refuses (E6011 `mode`) an encrypted disc's image written in the other raw/decrypted mode, instead of mixing the two.
- Retry passes find the edge of a damaged area in fewer reads of the bad sector.
- A fresh rip no longer inherits the mapfile, or a late write, of an earlier stopped rip still stuck on a hung output (the late write: not on Windows).
- A large damaged area on a slow output no longer fails the rip as stalled while it is being zero-filled, and the drive is set back to full speed when a rip ends inside one.
- A Stop during the last read of a retry pass is reported as a stop when no progress reporter is set. A retry pass ends as soon as the image can no longer be written.
- Progress no longer lags behind recovered data in a long unreadable area, ends a retry pass on its final counts, and keeps early damage in the pending bytes. A title whose damage cannot be known is reported entirely bad even when its extents are unknown.
- Mapfile sizes and positions without `0x` are read as decimal, or octal with a leading `0`, instead of hex.
- A mapfile with too many entries is refused, one with very many old key lines loads quickly, and an oversized `.names-undo` file is not read into memory.
- When the decrypted folder rename is skipped or rolled back because of a file error, the log says why, and an unreadable mapfile is reported as names kept. The log no longer says "refusing to resume" when a rip of another disc starts fresh.
- **Copying an image onto itself, remuxing onto the image being read, or writing into the disc folder being read is refused**, links included. It destroyed the source.
- **A title run or remux from a partly staged image is refused (E6022) when the title was not fully read.** It muxed zeros.
- **`extract_tree` and `extract_tree_with` refuse an AACS disc without keys (E7022).** They wrote encrypted files and reported success.
- **A remux or title run asked for an audio language the title lacks keeps every audio track and says so.** It wrote a file without audio, over the old one when replacing.
- A complete image that was cut short afterwards keeps what it still holds; only the lost part is read again.
- A Stop or a timeout on a hung share returns within seconds. It could wait for the share forever. If the share stays hung, the temporary files can outlive the run.
- A one-pass image run or `recover_to_iso` cut short by a drive fault says so, and asks for a power cycle. It looked like disc damage. A patch pass ended that way is no longer logged as completed.
- An image run with `RunWith::scope` and no `passes` reads only that scope.
- `RunWith::keys` is used when the run opens the source itself. The key sources were asked anyway. `RunWith::events` also gets the passes of image and folder runs.
- A raw mux of an opened image needs no key, and a held title with `batch_sectors` 0 muxes. Both failed.
- `preflight` blocks a single-pass image or folder job whose keys cover only some titles.
- `Report::Image`'s copy is not complete when the recovery is not.
- A title number past the end is a title range error, and a stream choice on a container source says why it is refused.
- Title runs report opening their source (`Phase "open"`, `SourceOpened`).
- A failed title's file that cannot be removed is named in the log.
- An HD DVD's image, and a decrypted image made by the engine, open with the scan of the disc they came from. Both were refused as another disc's (E6011).
- A Volume ID given with keys already held is used when another title needs a key. The disc was asked for again (E7034).
- A staged remux whose staging path is the target under another name (a linked folder, other letter case) is refused (E9079). It deleted the file in the library.
- A remux that waited for another one of the same file is refused at once when the file now exists, not after muxing the whole title.
- A remux no longer leaves `<target>.partial` behind on shares that publish by hard link.
- `preflight` no longer blocks a title because of forensic keys only another title needs, nor an image or folder copy because of its stream or episode choice. It now blocks a drive read test (`null://`) whose keys do not cover the whole disc.
- A title run that reads an image without opening it warns when the image's mapfile cannot be read.
- Syncing and verifying report their speed and time left; they looked stalled.
- Muxing, copying and extracting between fast disks show speeds above 1 GiB/s.
- A key refusal before the first title also sends `Event::TitleFailed`.
- **An ISO whose rip was stopped part-way is refused (E6022) as the source of an ISO copy or a folder.** The sectors never read were written out as zeros and reported as a success. Recorded damage does not refuse it.
- A staged MKV rip over a partly copied whole-disc image retries only the sectors it needs, no longer fails with E6021 for a stream file it does not need, and leaves damage elsewhere on the disc out of its pending and unreadable counts. That damage stays retryable; it was written off as unreadable.
- A staged rip is no longer complete, or rated Clean, over damage in a ripped title that lies outside what was staged.
- Under `OnPatchFailure::Finish` and `AfterWedge::Stop`, a drive that is gone or empty when a retry pass starts ends the run as wedged and resumable. Its damage was written off as unreadable.
- When the disc may have been changed during a retry pass and cannot be checked, the pass ends (E4000) instead of writing what may be another disc's data. A drive that is not ready yet is waited for.
- `bytes_bad_in_title_from_mapfile` reports the recorded damage, up to the title's size, for a title with unknown extents. It said 0. It reports `u64::MAX` when neither the map nor the title's size can be read.
- A recovery resuming a mapfile that does not name its raw/decrypted mode reports the progress it starts from, not zeros.
- A mapfile with too many gaps or scope ranges is refused, and the largest one accepted can be saved and loaded again.
- Retry passes no longer read a sector again that the sector before it already brought back.
- A sequel whose number is joined to its word (`DUNE_PART2`, `GUARDIANS_OF_THE_GALAXY_VOL2`, `TOY_STORY3`) is looked up under its own number and no longer filed as the first film.
- A disc label with a season number above 99 ("F1 Season 2021") keeps it in the title and is no longer filed as a film of the shorter name.
- A TV disc that TMDB matched to a film no longer takes the episode names of an unrelated show.
- Languages can be given by their everyday English names, such as Greek, Cantonese, Mandarin, Farsi or Punjabi.
- `zh-yue` means Cantonese and `zh-cmn` Mandarin, no longer any Chinese track.
- A rejected TMDB key is logged for every client that meets it, not only for the first one in a minute.
- A label that joins season and disc ("FARGO_S2D3") is read as that season and disc of a TV show. It was filed as season 1, disc 1, or as a film.
- A format code run onto a title ("TOY_STORY4K", "DESPICABLE_ME3D") is no longer read as a sequel number; such a disc is held for review.
- A one-word sequel ("CARS2", "APOLLO13") is found under its title.
- The language names Konkani, Dogri, Marwari, Ainu and Fang match the codes discs carry.
- Language names are accepted in any case, accented letters included ("BOKMÅL").
- The episode suggestion no longer runs for hours on a disc with a huge number of titles or segments: the disc is held for review without one.
- A retry pass, or a resumed copy, with another disc in the drive is refused (E6011 `disc-mismatch`) when the image's volume descriptors show it, also for DVDs and unencrypted Blu-rays. It wrote the other disc's sectors into the image.
- A disc changed during a retry pass is also noticed when some of its volume descriptors were damaged.
- A Stop while the drive is checked for a changed disc ends the rip as stopped, not as a drive error.
- Retry passes on encrypted Blu-rays read along the disc's encryption units: a bad sector costs fewer failed reads, and less good data around it is left behind.
- A mapfile with comments at the end of its lines (ddrescue's annotated maps), with a file name in another encoding, or saved by ddrescue 1.30 while sweeping is resumed. It was taken for damaged and the image was started over.
- A mapfile from a current ddrescue keeps its "Created by" line.
- Damage is no longer reported as outside the main movie when the movie's place on the disc is not known.
- The damage list of an MKV staging shows only the damage in the part it reads.
- Retry passes over many small damaged areas report progress about four times a second, not twice per area.
- A resumed rip waits for a stuck earlier write to the same mapfile also when the path is spelled another way.
- A failed rename of the decrypted folder no longer leaves a `.names-undo` file beside the image.
- An MKV rip whose titles read clean no longer marks damage elsewhere on the disc as permanently unreadable when no retry pass tried it: a later run can still recover it.
- A stopped, interrupted or single-pass rip reports the damage it recorded in `lost_bytes`; it reported 0 while that damage could still be retried.
- The severity of a staged rip counts what every selected title is missing, not only the worst one.
- A rip whose output folder stops responding during a retry pass ends and can be stopped; it could hang for good.
- A drive that disappears as a retry pass starts is reported as a drive fault, not as disc damage, and an image that cannot be written no longer triggers a drive recovery.
- A Stop pressed while the drive is being recovered ends the rip as stopped, not as failed.
- A Stop during a staged MKV rip returns at once when the output folder hangs.
- The first pass of a rip no longer starts at the old progress when the image was deleted or cut short.
- A Stop during a remux's sync or check is seen at once on a slow or hung network share.
- A remux that lost data or left out a stream says so before it replaces the existing file.
- A failed title whose file cannot be checked is named in the log, so it is not taken for a whole one.
- A remux that could not be published says when an empty or unchecked file may be left at the target.
- A remux check that fails on the runtime reports the runtime it found.
- A default audio language that no track has, or that is not a language, is reported in the log.
- A second `null://` read test of a disc in the same process reads the disc again, also after its temp folder was removed.
- The debug output of a plan no longer shows the key service's URL, which can hold a password.
- An empty title list no longer blocks an image, folder or read-test job in preflight.
- Pressing Stop before a fresh rip starts no longer empties the image already at that path or drops its mapfile.
- A fresh rip over an image that cannot be written (read-only, or in use by another program) now fails without replacing that image's mapfile.
- A resumed rip that could not check which disc is in the drive no longer records that disc as the image's.
- Stopping a staged rip while its output hangs now reports the unread bytes of that staging, not of the whole disc or of an earlier one.
- A Stop that lands on a dead drive connection during the first pass now ends as a stop, not as a failure.
- A stopped rip, or one the drive ended, now rates its damage by all damaged sectors found, not only those given up on.
- Time at risk in the main title is now shown for titles whose size or duration the disc does not state.
- The log now says when the image could not be read to check that the same disc is in the drive.
- A very large mapfile that is not text is refused instead of using several times its size in memory.
- The first progress figures of a run over a staged image now count everything that run will read.
- An image whose mapfile is empty or cut short is no longer accepted as complete (E6022).
- On a full volume, a fresh rip that cannot start no longer leaves a partial old image that would pass for a complete one.
- Two remuxes that are given the same staging file no longer overwrite each other's output; the second waits for the first.
- A remux waiting for another one on the same file no longer gives up while the first is still writing its last data to disk.
- A disc label with a number joined to a word (`STEP_UP_2THESTREETS`, `ANOTHER_48HRS`) is no longer matched to the wrong film without review.
- Disc labels that end in the studio code `UPB1`, `UPB2` and so on are matched by title.
- The log now says when the TMDB address answers with something that is not TMDB, such as a login page.
- A drive capture no longer logs a failure for each command the drive does not support.
- Choosing streams by language name is faster on discs with many streams.
- Stop now works while an image is checked against its disc, and oversized key files in an image are no longer read.
- Disc text can no longer break or reorder log lines with line separators, direction marks or escapes.
- A null read test makes its temp folder private again before it uses it.
- A 3-D sequel whose title goes on after "3-D" ("Spy Kids 3-D: Game Over") is held for review, no longer filed as the first film, and `JAWS_3D` matches "Jaws 3-D".
- Titles with an apostrophe match labels written without it (`SCHINDLERS_LIST`, `OCEANS_ELEVEN`). They were always held for review.
- `BD25`, `BD50` and `BD66` in a label are the disc's capacity, no longer disc number 25, 50 or 66.
- A null read test runs when its temp folder is on a mount that cannot set permissions.
- A remux or title run whose mapfile is removed or stops being readable after the image was opened is checked against the copy read at the open, so never-read sectors are still refused (E6022); if there is none, it warns.
- A Stop while keys are looked up before the first title is logged as a stop, not as a key refusal.
- A clip opened from a disc folder whose key file cannot be read says so in the log.
- A drive capture logs a warning when a vendor READ BUFFER query fails instead of being refused.
- A remux queued behind a staged one that is itself waiting for its staging file no longer times out after 30 s (E9073).
- A disc image holding data that could not be decrypted is no longer reported complete: the run warns with the number of 6144-byte units, also when the copy is run again. The image is kept.
- Running a copy again with another disc in the drive is refused (E6011) instead of reporting the finished image as that disc's copy, also for DVDs and unencrypted Blu-rays.
- A Stop pressed while a pass is starting ends as a Stop, not as an error.
- If the disc may have been swapped and the drive connection drops before it can be checked, the retry pass ends instead of reading the other disc into the image.
- A swapped disc is also noticed when the image's disc descriptors cannot be read, and a descriptor that is the same on every disc no longer counts as proof.
- An image cut to less than 96 KiB is read again from the start.
- Using an image that was cut shorter than its mapfile says as a whole disc is refused (E6015) instead of giving a short disc.
- A rip whose output drive hangs while the disc drive drops out is no longer swept again into the hung output.
- On a full volume, an image that an abandoned writer still holds is kept with its mapfile.
- Adding titles to a staged image stops on a drive reset like any other sweep that reads.
- A USB bridge fault no longer uses up a slow drive's "not ready" retries.
- A damaged mapfile with a very long line no longer takes gigabytes of memory to refuse.
- A TMDB lookup gives up after 30 seconds when the DNS server does not answer, instead of waiting for as long as the system does.
- More language names are understood, among them Greenlandic, Gaelic, Limburgish, Letzeburgesch, Central Khmer, Navaho and Sepedi. They were refused as unknown (E9083).
- A title run from a staged or partly copied image is no longer refused because its mapfile could not be read a second time.
- Discs labelled "3-D" with a hyphen (`AVATAR_3-D`) are identified like those labelled `3D`.
- Episode suggestions no longer spend excessive time on discs with thousands of duplicate playlists.
- A rip whose image holds data that could not be decrypted no longer reports 0 ms of lost playback: the loss is reported as unknown (`main_lost_ms` is NaN), as a single pass already did.
- A rip that is stopped, or cut short by a drive fault, counts data that could not be decrypted in its severity. It could be rated Clean.
- Data that could not be decrypted is also reported and scored when the retry pass that read it failed, and when a Stop gives up on a hung output.
- A Stop pressed while an already finished copy is checked against the disc ends as a Stop, not as a finished copy.
- A Stop pressed during a read that then fails ends the sweep as a Stop, not as a read error.
- An image that lost part of its last sector is refused as a whole disc (E6015) instead of giving a disc one sector short.
- The warning about data that could not be decrypted says "up to 6144 bytes" a unit: on a DVD a unit can be a single 2048-byte pack.
- A title's output is always announced as opened before its first progress report; rarely, a progress report came first.
- An image whose earlier scan hit a read error on its AACS key file (a network share that failed for a moment) is scanned again when opened. It was refused as having no key until the caller scanned anew.
- The language names "Dimli" and "Kirmanjki" select tracks tagged `zza` (Zaza), as "Zazaki" and "Dimili" already did.
- A disc label ending in "(3-D)" is looked up without it, as one ending in "(3D)" is.
- When an image's length cannot be read, the warning names the image, no longer its mapfile.
- Copying a disc again over its finished image no longer erases the image and reads the whole disc again when the file is longer than the disc: only the extra bytes are cut.
- A retry pass with the wrong disc in the drive no longer shortens an image longer than that disc before refusing it. The extra bytes are cut only once the disc was shown to be the one in the image, and stay otherwise.
- A retry pass no longer fails because a sector next to the damage, which it reads only to warm up the drive, cannot be decrypted.
- A copy written straight to a block device (Linux) fails when the device reports that it did not store the data; it was reported complete.
- A single-pass or staged rip whose mapfile cannot be read back says so, instead of only reporting that it is not complete.
- After a Stop on an output that hangs, the good and undecryptable figures always come from the same save.
- Log: the warning about a drive that starts failing fast names its count as the pass's total errors, and sweep messages no longer name a function that does not exist.
- A UHD disc whose forensic segment table only reads on a later pass is decrypted with the keys found from the image; the blocks that need them were blanked.
- A disc label with its edition or format in brackets ("Avatar (Extended Edition)", "Avatar (UHD)"), or with "Director's Cut", is found under the film's own title. One with a bracketed region ("Shameless (UK)") is searched without it too, but the match is left for review.
- Damage smaller than one sector is no longer rated Clean or reported as 0 ms lost, and a partly damaged sector counts as a bad one.
- A resumed copy on a drive that answers nothing no longer shortens an image that is longer than the disc.
- An image longer than the disc is not shortened while an interrupted folder rename still has to be undone, so the next run can undo it.
- A retry pass no longer gives the drive up as stuck when it does answer but the sector read to warm it up cannot be decrypted.
- `OpenedImage::trace` lists the key sources asked when an image opens with the drive's keys because no forensic keys were found.
- A new rip to a linked image that an earlier, stuck rip still holds open logs a warning.
- A rip retried after the drive dropped off the bus no longer starts over and empties the image when its mapfile cannot be checked for a moment; it resumes, or stops with the error and keeps what was read.
- Stop now works while a staged remux waits for a hung network share to remove an old partial file or to open the copy for its final sync.
- Muxing titles out of an image that was cut short is refused at the start (E6015) when the image holds none of them whole.
- When the finished image cannot be examined for the decrypted-name step, this is logged and reported instead of passing silently.
- Progress keeps showing current damage figures while the output is slower than the drive.
- The language tag `ksh-oecher` (Aachen dialect) is accepted.
- The warning that an image in the other raw/decrypted mode is being overwritten is given only when it is. It also came when the rip was refused or stopped and the image was kept.
- Writing over a file in the `ADV_OBJ` folder of the HD DVD folder being read, or over that folder, is refused, like its other disc folders. It could replace the disc's playlist.
- A staged rip's damage rating counts what the titles miss outside the staged part also when the staged part has bad sectors. Such a rip could be rated Cosmetic with most of a title missing. A sector two titles share is counted once.
- A Stop on a slow or hung share can no longer leave a mapfile that calls sectors read whose data never reached the disk; they are read again on resume.
- An image opened with keys already held, and no scope, opens for the titles those keys were resolved for. It was refused (E7022) for any title but the first.
- An image opened with held keys is refused for missing forensic keys (E7026) only when the chosen titles need them, as `preflight` already judged it. An open for a raw mux (`KeyScope::None`) is never refused for them.
- A library folder for a title with no known year no longer ends in a period ("Monsters, Inc."), which Windows cannot use. A folder already named that way is not renamed.

## [1.8.15] — 2026-12-30

### Added

- `ImageScan`: an image's scan an app keeps from its open for the rip. The image is scanned again whenever the file may have changed, and always for a folder.
- `keys::drive_credentials_with`: the drive's host certificates from the keydb, read under a Stop.
- `drive::open_session_with`: a drive session under the caller's Stop.

### Fixed

- A title is picked for a language by its own audio tracks, not by those another version of the same DVD episode lists (freemkv#127).
- A Stop ends the wait for host certificates from a keydb on a pipe.

## [1.8.14] — 2026-12-28

### Fixed

- A second rip from the same opened image reports the key service's own error (E7035 to E7041), not an I/O error.
- A `.m2ts` opened through a symbolic link gets the key of the clip the link points to.
- A disc folder that changes while a clip's key is looked up is reported, not treated as "no key".
- `won_source` names the last source that gave keys, not the first, whose keys may not have opened the disc.

## [1.8.13] — 2026-12-25

### Added

- TMDB: `Client::problem` says why TMDB did not answer (key rejected, too many requests, another HTTP status, offline, unreadable), `Client::check_key` tests an API key, and `tmdb::poster` fetches a result's poster at thumbnail size, from TMDB's image host only.
- `Mapfile::is_raw`: whether the image a mapfile describes holds raw (as on the disc) or decrypted sectors, or `None` where an older mapfile does not say.

### Fixed

- Stop during a sweep or patch pass to a slow output always ends as a Stop, instead of failing when the data still on its way cannot be saved in time. The byte counts are then those of the last saved mapfile, and what came after it is read again on resume.
- A staged remux on Linux to a very slow destination (under about 280 KB/s) is no longer ended as stalled while it is still writing.
- A fresh sweep over an image that an abandoned earlier run may still be writing writes its zeros again, so the old bytes cannot stay in a damaged area.
- A Stop that a front end reports only once always reaches the drive reads in progress.
- Linux: the sleep lock is checked. Where the full lock is refused (over SSH, in a service), the idle lock is taken instead, with no password prompt on systemd 257 and later, then the next tool is tried, and the log says when none is held. The rip does not wait for the answer. A suspend you ask for during a rip is also held off; the docs now say so.
- Language tags: a name such as `Aka-Bea` or `War-Jaintia` is no longer taken for the language its first part is a code of, and a mistyped tag such as `en-frnch` is refused again. Locales such as `pt-BR`, `zh-yue`, `ca-valencia` and `en_US.UTF-8` are still accepted.
- Language tags: a POSIX locale without a territory, such as `eo.UTF-8` or `sr@latin`, is accepted.
- A TMDB lookup whose reply stalls or is cut off stops there, instead of waiting again for every shorter form of the title.

## [1.8.12] — 2026-12-18

### Added

- The host no longer idle-sleeps during a rip, recovery or remux (freemkv#115). Every long-running entry point holds a `KeepAwake` guard: a `systemd-inhibit`/`elogind-inhibit` sleep+idle lock on Linux, `caffeinate -i` on macOS, `SetThreadExecutionState` on Windows. Guards are counted, released if the process dies, and best effort (a host without the mechanism rips as before). Front ends may hold their own `KeepAwake` across several engine calls.
- `default_audio_language` on `TitleOptions` and `RemuxJob` to mark a preferred output audio track as default (`FlagDefault=1`), along with `canonical_language_code` and support for BCP-47 locale subtags and withdrawn DVD-era ISO 639-1 codes (`iw`, `in`, `ji`, `jw`, `mo`).

### Fixed

- Dead-bus transport failures during image copy/sweep recovery keep their own error code (`E4000`/`E5000`/`E1000`) instead of being relabeled as `E6000` ("disc may be dirty or scratched").
- `extract_tree_with` and `mux_title` now also acquire `KeepAwake`, and `write_undo` closes its temporary file handle before renaming it (avoiding Windows sharing violations).
- The locked cookie is 0.18.3, url 2.5.9 and serde_json 1.0.157, for RUSTSEC-2026-0594, -0592, -0649, -0650 and -0659.

## [1.8.11] — 2026-11-21

### Changed

- Built against libfreemkv's `Lang`, `ClipId`, Cow labels and `Arc` fields. `SelectionModel` borrows the scanned titles instead of copying them.
- Image reads for muxing are 3 MiB at a time, and front ends can choose the size.
- Sweep images and the mapfile sync every 10 s instead of every second.

### Fixed

- The mux log uses the scanned title's size for URL sources and omits an unknown size instead of showing about 0 B.

### Performance

- Sweep and patch batch buffers are recycled, the sweep queue is about 8 MiB, and zeros are not written into a sweep image that already reads zero.
- Mux write progress goes through atomics instead of a message per frame.
- Damage snapshots are rebuilt only when the damage changes. Keydb sources are shared per path across key acquisitions.
- A staged remux file is copied in the kernel on Linux. Cancel pollers a run watcher already covers are dropped, and the rest run on small stacks.
- Handler names and mapfile scope headers are no longer allocated on every lookup or write.

### Testing

- Added parser fuzz targets, a 90 percent coverage requirement, sweep and mux bridge benches, and many pinning tests.

## [1.8.10] — 2026-11-17

### Added

- One-based audio and subtitle stream indices, alongside language filters. Invalid positions on any selected title are rejected before output.

### Fixed

- Episode suggestions recognize exact shared-boundary partitions without trimming selected content. Alternate cuts no longer hide independent constituents, and neutral variant ties use canonical scan order. Suggestions still require operator confirmation.
- Overlapping title presentations reuse disjointness comparisons during Play All detection.

### Testing

- Added native Blue Planet II selection snapshots for three discs and synthetic shared-boundary, language, ordering and independent forced-subtitle regressions.

## [1.8.9] — 2026-11-11

### Added

- `SelectionModel::resolve_episodes` and `resolve_explicit`, the one title policy for the CLI, GUI and server: a proven roster runs as episodes, and an episode-intended pick without one returns `Resolved::Confirm` with a suggestion for the operator to confirm. `suggest_episodes` drops play-alls, folds partial-overlap variants into alternates and clusters by video, primary audio language and 15% duration gaps. An operator pick runs in the operator's order, with out-of-range and repeated indices dropped and exact aliases collapsed for episodes. `select` and `main_or_episodes` are unchanged.
- `MediaMetadata::resolve` (operator, then TMDB, then disc label), `episode_numbers`, `episode_leaf` and `layout::relative_path`, the shared episode numbering, naming and library folder layout (`Show (Year)/Season NN/Show S01E01 - Name.mkv`, `Title (Year)/Title (Year).mkv`).

### Fixed

- A season label or a TMDB TV match outranks a TMDB movie match for the kind; the operator's kind still wins, and an operator Movie drops the season, disc and first episode.
- An alias of a play-all is a play-all, not an alternate of a title in no set, and durations exactly 15% apart split into separate episode clusters instead of folding on float rounding.
- `sanitize_display` trims after stripping dots and truncating, so a name never ends in a space that Windows and SMB drop; `relative_path` keeps only a plain ASCII alphanumeric extension (else `mkv`), so `x.` and `x.mkv:evil` no longer give a trailing dot or an NTFS stream name.
- A non-finite title duration is skipped when aligning a disc to TMDB runtimes; one such title made every offset's average meaningless.

## [1.8.8] — 2026-11-01

### Changed

- Carry the 1.8.8 unified release version; no code changes.

## [1.8.7] — 2026-10-31

### Changed

- Decrypted ISO copies rename the root `AACS` folder to `SCAA` once after the last pass, instead of renaming `AACS/Unit_Key_RO.inf` to `Unit_Key_RO.bak`; every AACS file stays as the disc has it, and `Report::Image::names` reports the folder. An image a 1.8.6 run renamed gets the folder rename and keeps its `.bak`; a `<iso>.names-undo` a 1.8.6 run left is rolled back as before (same format).

## [1.8.6] — 2026-10-29

### Added

- Shared TMDB identification and episode naming for the CLI, GUI and server (moved from the freemkv app), with disc-order episode names for TV disc labels and an optional private API key.
- Combined film / episodes selection prefers authored episodes.

### Changed

- TMDB: a match is confident only when its year agrees with every year in the disc label; a response without results counts as a failed lookup, and lookup failures are logged with their cause.

### Fixed

- TMDB: disc labels with Disc 5 and higher, and spaced disc numbers after a season token (`SHOW_S1_DISC_2`), are matched like the rest of the set. A lookup stops at the first network failure, rejected key, rate limit or server error instead of trying every query variant, and still tries the next variant after a query-specific error.
- CLI, GUI and server: folder backups consume the same prepared disc reader as ISO backups, preserving clear navigation files and all source directories.
- Decrypted ISO copies rename `AACS/Unit_Key_RO.inf` once after the last pass, so a multi-pass or resumed copy never mixes renamed and original directory sectors; an unreadable metadata mirror sector is rebuilt from the main copy, and `Report::Image::names` reports the outcome. A stopped, wedged, raw or staged image, or one a disowned pass may still write, is never touched; an interrupted rename is rolled back (or finished) from `<iso>.names-undo` before the next run reads the image.
- Direct engine APIs (`copy`, `sweep`, `patch`, `recover_to_iso`, `multipass_rip*`) now write decrypted ISOs with the disc's own names; only `run` / `run_with` rename `Unit_Key_RO.inf`. A disowned patch consumer no longer writes the image.

## [1.8.5] — 2026-10-19

### Changed

- Carry the 1.8.5 unified release version; no independent changes.

## [1.8.4] — 2026-10-11

### Added

- `SelectionModel` (`from_titles`, `select`, `main_title`), `SelectionReview` and `SelectionReviewReason` (`key()`): title selection as one model. `select(&selection, &audio, presentation)` returns the titles or the review the selection needs; `main_title(&audio, presentation)` is the infallible MainMovie pick. `From<SelectionReview> for libfreemkv::Error` is E9086.
- `is_language_tag`: front ends validate a language tag at input, since main-title selection does not report one it cannot match.
- Preflight reason `selection-review-required` (detail = the review reason key, e.g. `missing-episode-roster`) for an `Episodes` selection the disc's evidence does not prove.
- `MultipassOpts` carries the recovery policy as data: `max_sweep_attempts`, `resume_sweep`, `on_patch_failure` and `after_wedge`, with the enums `OnPatchFailure` and `AfterWedge` and `impl Default`.
- `RecoveryEvent::PatchFailed`, reported when a failed patch pass ends the passes under `OnPatchFailure::Finish`.
- `keys::covers_scope` (a key set for this disc that covers a scope, AACS where the scope reads an AACS disc) and `keys::drive_credentials` (host certificates from a keydb).
- `RemuxUnpublished` (`of(&io::Error)`, field `kept`): the verified output a remux kept when its target filesystem could not publish without replacing.

### Changed

- **HD DVD recovery** pass-1 batches are 32 sectors (one physical ECC block) instead of 16, so damage jumps also double (32 to 64 MiB first jump, cap 2 to 4 GiB) as on Blu-ray. v1.8.3 mapfiles still resume.
- **Recovery progress** reports as its main title the first title the job delivers (for `MainMovie`, the cut the audio filter picks; for a selection needing review, its first candidate) instead of always title 0, in `bytes_bad_in_main_title`, `main_title_*` and `disc_duration_secs`, on every job-driven recovery: `multipass_rip` and its single pass, a `Plan` image run with or without `RunWith::passes`, and `recover_to_iso`. A selection that resolves to no title reports none. A `Plan` image run's recovery follows `Plan::streams` (its audio filter) as its title run does. `MultipassResult::main_lost_ms` still sums every measured title. The job-less `copy`, `sweep` and `patch` still report title 0.
- **`resolve_selection` signature**: `resolve_selection(&disc, &selection, &audio, presentation: Option<&str>)` returns `Result<Vec<usize>, SelectionReview>` (it was `resolve_selection(&disc, &selection) -> Vec<usize>`). It is the one disc-level resolver, also used by preflight, title runs, remux and multipass.
- **`Selection::Episodes` is the authored episode roster**, with equivalent presentations deduplicated, in place of the similar-length cluster guess. A disc without complete roster evidence is a review (E9086 on a run, `selection-review-required` in preflight), never an empty or guessed list (a roster naming no episode is `incomplete-episode-roster`); key scopes and loss measurement use the review's candidates.
- **MainMovie** stays title 0 unless another cut of it carries more of the wanted languages (`presentation_language`, else the audio filter's languages). A cut qualifies when the content it shares with title 0 is in the same order in both and is more than half of each, compared on libfreemkv's format-neutral `selection_evidence.segments`, with one rule for DVD, Blu-ray, UHD and HD DVD. Exact aliases and seamless-branching extended cuts qualify; logo-sharing extras, reordered decoys and separate full copies do not. An episode of a play-all qualifies only if it is itself more than half of the play-all's content, so one of three or more comparable episodes does not. Remux's default title uses the same pick.
- MainMovie never holds for review: an invalid or unmatched language keeps title 0. E9086 is for episode-roster reasons only.
- **Recovery hosts**: `PassHost` loses its `resume_sweep`, `sweep_attempt`, `patch_failed` and `continue_after_wedge` hooks (breaking for hosts that implemented them); their policy is in `MultipassOpts`. `MultipassOpts` gains four public fields, so struct literals need `..Default::default()`. A zero `max_sweep_attempts` counts as 1.
- An image opened without an explicit key scope scopes its keys to title 0, the MainMovie pick with every audio kept (`rip_scope` with no titles likewise). MainMovie never needs review.
- **`Event::OutputOpened`** gains `file: Option<(u64, u64)>`: the opened file's identity (device and inode, or volume serial and file index), which libfreemkv reads from the mux's own handle; `None` for a non-file sink or when it could not be read. A pattern that names the variant's fields without `..` must add it, and a struct expression constructing the variant must add `file` too.
- `OpenImageOptions::halt` also stops the image scan, not only the key resolve, and an open whose halt is already raised now returns `Halted`, even with held keys or a pre-scanned disc.

### Fixed

- The locked rustls is 0.23.46, for RUSTSEC-2026-0346, -0347, -0348 and -0349 (TLS secrets in `Debug`, ECH, certificate decompression, key-exchange downgrade).
- Image and folder title runs resolve their selection against the scanned disc; `MainMovie`, `Longest` and `Episodes` were taken as title 0 without a scan.
- Such a run opens the image once (one engine scan, under the run's Stop) and resolves its selection on that open, so a non-explicit selection gets the sidecar and identity checks, and errors, of the explicit title. libfreemkv's mux still probes the image itself.
- A remux target that appears before publication is the typed E9084 refusal; on a filesystem without hard links the old fallback rename could overwrite it.
- An incomplete image mux is no longer counted as written (Halted after a Stop, else E9078).
- A single subtitle list (normal and forced equal) is checked once in preflight over every subtitle (detail `subtitle`).
- The staged copy's speed and ETA come from `SpeedEstimator`.
- A failed or stopped image title removes the file at its destination only while it is still the regular file its own mux opened: the file's identity (device and inode, or on Windows volume serial and file index) is the one libfreemkv reads from the mux's own handle at the open (`Event::OutputOpened`'s `file`), and the path is checked against it, without following a symlink, before removal. A file put there after the open (renamed in, or deleted and recreated) is left, as is one the title's mux never opened (a file that appeared while the title ran, an earlier rip), a symlink at the destination (the link is never removed), and any file when the mux reported no identity. Two limits remain: the identity check and the unlink are separate steps, so a file replaced in that instant (or one a share's cached lookup hides from the check) can still be removed; and FAT/exFAT file IDs may be reused by a deleted-and-recreated file, as may NFS ones when another client unlinks the open destination. Only file sinks (`mkv://`, `m2ts://`, `mp4://`, `mpg://`, `fvi://`, `chapters://`, `json://`) are ever removed; a network, stdio, null or folder sink never is.
- A remux with no title keys the title it picks with the job's audio (one resolve over that cut); a held key set covering only that cut no longer refuses E7022 for title 0.
- A remux whose target filesystem can neither hard-link nor rename without replacing fails with a coded I/O error (E5000, kind `Unsupported`, payload `RemuxUnpublished { kept }`) and keeps the verified output for a manual publish, instead of an uncoded error that deleted it. It is kept under the first name it can take of `<target>.verified`, `<target>.verified.<n>`, then (when all of those are taken or cannot be created, e.g. too long for the folder) `freemkv-remux-<n>.verified` beside the target, and a retry never sweeps it. Each name is first created empty and exclusively (`O_EXCL`), then the output renamed over that placeholder: a file already at the name is never replaced and two remuxes in one folder never keep to the same name; only a writer that replaces the placeholder itself before the rename loses its file. If no such name can be taken, the remux fails E5000 (kind `Unsupported`) with no `RemuxUnpublished` payload and keeps nothing. Every other publish failure, a replacing rename's included, is coded E5000 with its own kind. The error shows its E5000 text once: `RemuxUnpublished` has no `source`.
- A remux reports `TitleDone` with the title's verdict: an incomplete or stopped mux is `TitleDone(Err)`, as for image titles.
- A title run or remux over a source with no titles is E_NO_STREAMS (as the mux reports it), not an invalid destination URL or a title range error.
- A Stop wins over the error of an image scan it interrupted (`Halted`), and a loose clip's disc-folder scan runs under the run's Stop.
- A raw or key-holding title run keeping every stream muxes `MainMovie` (title 0) with no image scan, as 1.8.3 did.
- A keyed image title run whose selection the probed disc refuses (e.g. E9086) reports `Event::Keys` without a ring, as a refused open does.

### Removed

- `title_roles`, `TitleRole` and `episode_titles`: the structural play-all hint and similar-length cluster; `resolve_selection`/`SelectionModel::select` with `Selection::Episodes` is the episode set.

## [1.8.3] — 2026-10-08

### Changed

- Carry the 1.8.3 unified release version; no independent runtime changes.

## [1.8.2] — 2026-10-08

### Changed

- Key-set tests follow libfreemkv 1.8.2's trusted CPS units: with one declared unit the main title's key keys every file, and on a multi-unit disc a file's one encrypted unit names its key. No behaviour change.

## [1.8.1] — 2026-10-07

### Changed

- Unit tests live in `*_tests.rs` side files; the legacy-key and halt-load guards treat `#[cfg(test)] #[path]` side files as test code, with the same rules. No behaviour change.

## [1.8.0] — 2026-10-05

### Added

- Multipass treats a DVD title (`ContentFormat::DvdPs`) as standard definition.

- **`run_with(Plan, RunWith, sink)`**: what a front end already holds goes beside the plan in `RunWith` — key sources, the rip's `KeyRing`, a `Held` source (a drive session, a scanned disc and reader, a disc under a `PassHost`, or one scanned title over a held drive), `TitleOptions` (resolved PIDs, skip read errors, read batch), recovery `passes` (`MultipassOpts`) and a staged `scope`, `locked` (the front end holds the image lock), its own `Halt` and its own `libfreemkv::Events` listener. A title plan (`mkv://`, `m2ts://`, …) now runs: one title off the held drive or title, or the source opened here (a drive scanned and keyed over the title; an image's keys acquired over the title, a loose clip's from its disc folder) — `Report::Title { outcome }`. `Report::Image` carries `recovery: Option<MultipassResult>` and `disc: Option<Box<Disc>>` (the run's own open only). `dir://` writes through libfreemkv's `TreeSink`.
- **One recovery loop for every front end**: `PassHost` (the reader the passes read, plus hooks: resume decision, sweep attempts, transport recovery, before each patch pass, a failed patch pass, a wedged pass) and `ReaderHost`; `Event::Recovery(RecoveryEvent)` reports each pass start and end, the patch loop's start, a Stop, an unreadable mapfile, convergence, no progress, the promotion (with the promoted `Mapfile`) and an unmeasurable loss. The server's pass loop now runs here.
- `drive::open` / `drive::open_session`: the front ends' one door to a drive device (eject, `info`, recovery re-open). `stream_info(url, keys, halt)`: a container or stream source's one title.
- **`run(Plan)` / `run_with(Plan, sources, sink)`**: the engine's one request type (`Plan`: source and destination URLs, titles, streams, `raw`, `multipass`, key-source parameters as `KeyParamsData`, `force`) and its entry. A whole-disc plan (`iso://`, `null://` from a drive, `dir://`) opens the source, acquires the keys it needs (none when raw), takes the image's artifact lock, copies (resumable against the image's mapfile; recovered over passes when `multipass`) or extracts, and returns a `Report`. `Plan::output()` names the chain the destination selects. `Event::SourceOpened`, `Event::Keys` and `Event::Pass` let a front end render the run.

### Changed

- **A decrypting multipass recovery resumes its image and keys its patch passes**: the sweep resumes a mapfile written in the run's own raw/decrypt mode (a decrypting recovery always swept from the start), and patch passes read with the rip's key ring (they were given none, so a decrypting patch pass over an AACS disc refused). A Stop that lands as a patch pass ends counts as a Stop (no promotion).
- **A multipass recovery decrypts unless raw** (CLI, GUI, server): decryption is no longer tied to the read policy, so `recover_to_iso` and `multipass_rip` run a decrypting multipass job (sweep and patch passes decrypt in place) instead of refusing it with E9082, and `preflight` no longer reports `multipass-requires-raw`.
- Remux and multipass refusals carry libfreemkv error codes instead of English text: verify failure E9077 (`<kind> [<have>/<want>] <path>`), incomplete mux E9078, invalid staging path E9079, staged copy size mismatch E9080 (`have/want`), lost copy/verify worker E9081, and existing target E9084. An unknown stream language is E9083 (`StreamSelError` converts into `libfreemkv::Error`). A non-finite muxed runtime fails verify as `no-runtime`.
- Mapfiles no longer store keys or the raw Volume ID: only the disc hash (`# freemkv-disc:`) and a Volume ID fingerprint (`# freemkv-vidfp:`). Key and VID lines in an older mapfile become fingerprints and are removed the next time it is written. `build_key_fetch` and `OpenedImage::key_fetch` are removed; `OpenedImage` carries `keys`, `sources` and `prescanned`.
- A key service whose address lookup fails for a moment is kept and retried before the rip starts, instead of being dropped.
- The on-arrival key stop (E7022, E7032) ends every pass: it is never retried, skipped or recorded as disc damage.
- `RipOutcome::Failed` gains `data`: the failing error's language-neutral data (`E<code>: <data>`, e.g. a disc hash). A key refusal before any title is reported as the first title's `TitleStart` / `TitleDone(Err)` with the typed error.

- Whole-disc decrypt (disc → ISO) uses libfreemkv's shared `whole_disc` reader, the same one as freemkv's image → ISO path. A stream file no title plays that is encrypted, with no held key opening it, refuses before the copy with E7032 (rip to MKV or make a raw copy) instead of E7013. A key must open two probed units before it keys such a file. A file with no proven key on a multi-key disc stops the pass at its first encrypted unit with the same E7032, and the scan log says why. An AACS disc with titles but no stream folder now fails with E6003, naming the folder, instead of E7013.

- `copy`, `sweep`, `patch`, `ensure_whole_image` and `ensure_titles_staged` return libfreemkv's typed error instead of the generic I/O error (E5000) when an I/O error carries one: a mapfile for another disc is E6011 (`disc-mismatch`), a damaged mapfile E6011, and a stalled or lost output flush E9056/E9057. An output flush stall is no longer read as a drive transport failure.

- Remux: a Stop before the rename ends Halted with the target untouched; once the rename has happened, a failed folder sync is only a warning and the remux is Done (`replaced`, `Event::Replaced`). The staged copy to the library folder stops on Stop and fails E9073 after 60 s with no bytes written; a stopped or stalled copy empties the local staging file at once. A non-UTF-8 mux destination (the target's `.partial`, or the staging file) is refused with E9002 before anything is written, as is a non-UTF-8 disc folder source (before it is opened). A remux waiting on `<target>.lock` no longer times out (E9073) while the holder's sync or verify is making progress. Refusing an existing target (`AlreadyExists`) is E9084 (`E9084: <path>`).

- Mapfile loading: a ddrescue mapfile whose current-position line has status `F` or `G` now loads; a file over 256 MiB, a status field longer than one character (`+garbage`) or a data line with extra fields is refused as damaged (E6011), so a resume starts a fresh sweep instead of trusting it; split same-status runs are merged on load.

- `copy`, `sweep` and `patch` refuse up front with E6021, naming the file(s), when the drive's bus map could not locate a bus-encrypted stream file (its File Entry was unreadable), raw copies included: the image would carry those sectors still bus-encrypted. MKV rips and `extract_tree` still run on such a disc.
- A Stop that interrupts a sweep read ends the pass halted (`copy`/`sweep` return `halted`, not `Err(Halted)`); the interrupted range stays unread instead of being zero-filled and recorded as damage.
- A sweep resume whose mapfile cannot be read (EIO, EACCES) fails with that error instead of deleting the mapfile and starting over; only a damaged mapfile still restarts the sweep.
- A sweep or patch whose output write fails stops reading at once and fails with the write's error (not "consumer gone"); a failed write or final fsync no longer flushes the ranges behind it as Finished.
- Sweep progress ticks every 250 ms. `work_done`/`work_total` run over the pass's scope (an MKV-staging sweep goes 0-100%), and a resumed sweep's first ticks include what the mapfile already held.
- `ensure_titles_staged` also refuses (E6022) a staged title whose sectors were never read (a staging sweep stopped part-way).

- A mux's final progress tick (sync/mux 100%) is delivered instead of dropped; disc-borne text (playlist name, failure detail) reaches `Sink::log` with control characters escaped.

- A per-title key top-up keeps its original refusal (e.g. E7028, or an OS error's kind and errno) instead of E7022 or E6011 on later titles; an OS error reading an image's key file is reported as that error, not a disc mismatch.

- A multipass re-run on the same image resumes from its mapfile instead of wiping it: sectors already recovered are not read again. A mapfile this version wrote for another disc (known disc hash or VID fingerprint) is refused (E6011 `disc-mismatch`) while its image exists; with the image missing or empty it is dropped and the rip starts fresh. Multipass still starts fresh over a mapfile written by an older version or by a decrypting rip.
- Mapfiles record whether the image is raw or decrypted (`# freemkv-raw:`). A rip in the other mode overwrites the existing image, with a warning, instead of mixing raw and decrypted sectors in it.
- Multipass loss and convergence are measured over the titles `Job::selection` picks, not always the first title.
- Halted or wedged multipass results report `main_lost_ms` as NaN (unmeasured) when damaged or pending bytes remain, instead of 0.0.

### Fixed

- `run` / `run_with`: a raw title off a drive acquires no key (it failed when no key was found); a stream filter on an `iso://`/`dir://` title is resolved against the image's scanned title (it was refused as an invalid source URL), and an unknown language is E9083; a raw `dir://` plan is refused with `DirRawRejected` instead of being extracted decrypted; a title run's Stop is watched from the start (drive open, scan and key lookup), not only once the mux starts. `KeyParamsData`'s `Debug` no longer prints the key-service token.
- `mux_title` keeps the caller's `MuxOptions` raw flag and title index when the input options leave them unset (a raw `dir://` remux was decrypted). `mux_title_session` (no caller, no keys) is removed.
- `run_episodes`: when every episode fails, the rip is `Failed` with the last failure, not `Ok { titles_written: 0 }`; each dropped episode is logged.
- Multipass recovery: an existing mapfile it cannot read (EIO, EACCES) fails the run instead of being swept over; a mapfile of the other raw/decrypt mode goes through the sweep's own checks, so another disc's image is refused (E6011), not overwritten; pass 1 starts from the resumed map's counts. `loss_aborts` / `should_abort_for_loss` follow `loss_verdict`: an untimeable (NaN) loss never exceeds a positive tolerance. An ISO's `loss_verdict` counts the whole disc even with no titles. `plan_passes` caps retries at 253 so `total_passes` counts every pass.
- Sweep and patch make the image durable before the mapfile's periodic save records those sectors Finished.
- `copy` restarts clean over a damaged mapfile, as `sweep` does; a scoped sweep resuming a whole-disc mapfile no longer narrows it to the scope; `ensure_titles_staged` refuses a title the disc does not have (E6005); a device output is not mistaken for a missing image; the first sweep ticks keep zero-filled damage pending.
- Patch: a prime read of an already-good sector neither rewrites it nor resets the early hand-off; patch progress counts only damage inside a staged image's scope; SET CD SPEED is sent only when the drive's speed changed. A NOT READY block past its retries no longer leaves the next block without any.
- Preflight judges a multipass job's key set over the whole disc, as its passes do.
- TV episodes: content dedup compares a title's whole extent list, so episodes sharing an opening clip are all kept.
- An untagged stream is `und`: a request for `und` keeps it, as the refusal's "available: und" suggests.
- A loose clip's disc folder that fails with an OS read error (EIO, EACCES) reports it instead of opening keyless; a top-up refusal is no longer replaced by an unreadable sidecar's error; a drive-capture transport failure is logged.
- `preflight` counts a job's key set as usable only when it covers the selected titles, instead of reporting Ready for a title the set cannot decrypt.
- `preflight` refuses a requested language tag that names no language with the new reason `unknown-language` (detail = the tag), instead of passing the job to fail after the image opens, or blaming the disc with `language-unmatched`.
- `episode_titles` picks the largest group of similar lengths; between equal-size groups it keeps the longer unless that one is a play-all of the other (it plays their extents or runs their summed length), so an episode beside a play-all is kept and equal numbers of extras don't displace episodes. Titles with no extents are never dropped as duplicates.
- A `Halted` error with no cancel behind it is `Failed` in every build profile; debug builds no longer panic on it. A Stop seen once through a `Sink::should_cancel` that later returns false still ends the op as Stopped.
- Patch passes report speed over the fixed 10 s window, so a recovery burst shows promptly.

### Added

- `multipass_rip_staged`, `mkv_staging_scope`, `sweep_scoped` and `ensure_whole_image`: an image staged for an MKV rip reads only UDF, nav/AACS files and the chosen titles (AACS BD Pre-recorded 0.953 §3.7: none of it bus-encrypted), so a disc with an unlocatable bus-encrypted stream file still rips to MKV. The scope is recorded in the mapfile (`# freemkv-scope:`), where `stats()` leaves the unread rest out of pending. `copy` and a whole-disc `sweep` over a scoped mapfile refuse with E6021 until every stream file is located, then fill the rest; `patch` re-reads only in-scope damage. `ensure_whole_image` refuses a staged image as a whole-disc source with E6022, and `ensure_titles_staged` refuses (E6022) muxing a title from it whose extents lie outside its scope. A staging image is whole only when it is kept and every stream file was located.
- `ImageSource`, `scan_image` and `open_image`: one path to scan an ISO or disc folder and resolve its keys.
- Keys up front, memory only: `keys::resolve_for_rip` resolves a rip's keys once, before any output, into an in-memory `KeyRing` that every pass and mux reads; nothing asks a key source after it. `keys::rip_scope`, `keys::key_status` and `open_scan` (a drive scan with no key call) go with it. `extract_tree_with` extracts a decrypted folder through the set. `Job`, `CopyOptions`, `SweepOptions` and `PatchOptions` gain `keys`.
- `open_image_with(src, OpenImageOptions)`: open an image with a key set the caller already holds (`KeyInput::Known`, no key-service call), with a set plus a top-up (`Seeded`), or by resolving (`Resolve`), and with an already-scanned disc (`disc`), in which case an `iso://` image is not rescanned. A `dir://` folder is always scanned, so a pre-scanned disc given with one is refused (E7013). `open_image` calls it. `mux_image_titles` muxes each title from the disc the open already has instead of rescanning the image per title, so a staged ISO whose playlists were never read still muxes.
- E7034: an image whose keys need the disc's Volume ID (its sidecar mapfile has a VID fingerprint) stops before writing anything and asks for the disc, instead of E7022.
- `mux_image_titles` (the desktop app's image mux loop, with `MuxPlan` and `mux_options`), `verify_mkv` (size, tracks, and the muxed runtime from the file's Cues against the title) and `remux_iso`: mux one title to `<target>.partial`, fsync, verify, then rename over the target; on failure the partial file is removed and the target left untouched.
- `Sink::event` with typed `Event`s (phase, title start/done, verify, replaced, output opened); the default ignores them.
- `error_code` and `parse_error_code`: the one reader of libfreemkv's `E<code>[: data]` error form; they read codes exactly as `libfreemkv::error_code` does.
- `open_scan(.., raw_copy)`: a raw disc→ISO copy scans on past an unreadable AACS key file (E7031), as the CLI's `--raw` does.
- `keys::key_url_rejection`: why a configured `key_url` was dropped (it is also logged once per factory, fault kind only).

### Removed

- The legacy key path. `copy`, `sweep`, `patch`, `preflight`, `recover_to_iso` and `multipass_rip` decrypt AACS only through the rip's key set (`keys` / `Job::with_keys`); without one, a decrypting rip of an AACS disc refuses (E7022) whatever keys the scan left on the disc. With no set, a mapfile's old key fingerprints are not checked against the disc's keys.
- `CopyOptions`/`SweepOptions` `vid` and `unit_keys`, and `key_fetch` on all three options; `PatchOptions::for_patch_pass` drops its `key_fetch` argument.
- `Mapfile::{vid, set_vid, set_unit_keys, unit_keys}`; `Mapfile::{set_vid_fingerprint, vid_fingerprint}` remain.
- `resolve_disc_keys`, `resolve_keys`, `open_scan_resolve` and `open_scan_resolve_with`: use `keys::resolve_for_rip`, `keys::key_status` and `open_scan`.

## [1.7.7] — 2026-09-26

### Maintenance

- Replace comment-overflow documentation with concise source contracts and README instructions; enforce the shared comment policy in CI.

## [1.7.6] — 2026-09-26

### Fixed

- Whole-disc decrypt (ISO → ISO) now declares its content extents, so clear filesystem sectors pass through instead of failing the sweep; a decrypt refusal that does occur keeps its own `DecryptFailed` code instead of the misleading `E6000: <lba> 0x00` (#55).

### Maintenance

- Killed 11 surviving mutants in the recovery/mux/resolve paths; the remaining 27 are documented as equivalent.

### Changed

- Version aligned to 1.7.6 for the unified release alongside the freemkv 1.7.6 Linux desktop shell (issue #56).

## [1.7.5] — 2026-09-23

### Changed

- Version aligned to 1.7.5 for the unified release. No functional changes to this crate; the release is driven by freemkv-unlock mirroring the freemkv-firmware 0.9.0 ABI (the drive's `Ake` and `Bus` levers retired into a single `Encryption` lever).

## [1.7.4] — 2026-09-21

### Changed

- Aligned to libfreemkv 1.7.4 `KeyStep` (new `matched_entry` / `store_entries` fields).

### Maintenance

- CI moved to the central reusable workflows.

## [1.7.3] — 2026-09-19

### Changed

- Unified release with freemkv 1.7.3 (`info --share` disc-structure capture for bug reports + the multi-angle UHD main-title fix in libfreemkv; see the libfreemkv/freemkv 1.7.3 notes). No functional changes to this crate.

## [1.7.2] — 2026-09-18

### Changed

- Unified release with freemkv-unlock 1.7.2 (firmware ABI v2). No functional changes to this crate.

## [1.7.1] — 2026-09-14

### Changed

- Version aligned to 1.7.1 for the unified release (freemkv-unlock 1.7.1 LibreDrive unlock fix); no functional changes.

## [1.7.0] — 2026-09-02

### Changed

- Version aligned to 1.7.0 for the unified release. Internal CI/lint hardening (stable-clippy MSRV split, cargo-deny dependency-audit gate, audience-based comment-guard).
- Internal: de-duplicated the drive-info privacy-masking policy into one `mask_char` shared by `mask_string`/`mask_bytes`, and added coverage for the strict decrypt gate (a key-source failure surfaces rather than passing as decryptable). No API change.

### Docs

- Corrected USING_THE_ENGINE.md: the MSRV is 1.88 (single-sourced from `Cargo.toml`, resolved by CI rather than pinned), and the dependency snippet reflects the git-tag patch layout.

## [1.6.14] — 2026-08-31

### Changed

- Version aligned to 1.6.14 for the unified release.

## [1.6.13] — 2026-08-28

### Changed

- Version aligned to 1.6.13 for the unified release.

## [1.6.12] — 2026-08-27

### Fixed

- A mid-rip UNIT ATTENTION (media changed / disc remounted or swapped / bus reset) now aborts the pass to reacquire and re-verify the disc, instead of treating the change as a bad-sector skip that silently drops data.

### Changed

- Comment and documentation cleanup.

## [1.6.11] — 2026-08-26

### Changed

- Version aligned to 1.6.11 for the unified release. No functional changes to
  this crate; the release was driven by the libfreemkv main-feature selection
  improvements and the autorip mux-quarantine fix (see the libfreemkv and
  autorip 1.6.11 notes).

### Added

- Codecov coverage reporting and badge.
- Substantially expanded unit-test coverage.

## [1.6.10] — 2026-08-23

### Changed

- Version aligned to 1.6.10 for the unified release. No functional changes to
  this crate; the release was driven by libfreemkv (TrueHD/MLP audio now resyncs
  to the next major-sync access unit after a source transport-stream
  discontinuity, instead of splicing post-gap audio mid-stream — fixing
  decoder-choking seams on discs whose stream carries a continuity-counter gap;
  see the libfreemkv 1.6.10 notes).
- MSRV lowered from 1.97 to 1.90 (`rust-version` in `Cargo.toml` and the CI
  toolchain pin). 1.90 was the lowest toolchain that built, linted, and passed
  the test suite clean; 1.85 fails because libfreemkv's `build.rs` uses
  let-chains, stabilized in 1.88.

## [1.6.9] — 2026-08-22

### Changed

- Version aligned to 1.6.9 for the unified release. No functional changes to
  this crate; the release was driven by autorip (automatic per-episode TV
  ripping — each episode named `S{NN}E{MM}`, with TMDB runtime-aligned episode
  numbering across multi-disc seasons — a Manual Rename option, and a unified
  per-disc staging state file — see the autorip 1.6.9 notes).

## [1.6.8] — 2026-08-21

### Changed

- Version aligned to 1.6.8 for the unified release. No functional changes to
  this crate; the release was driven by autorip (webhooks now fire per pipeline
  stage — Rip / Mux / Move — with the Rip hook firing the moment the drive is
  free again, plus a Ripper-tab activity-banner fix so it also shows during
  moves — see the autorip 1.6.8 notes).

## [1.6.7] — 2026-08-21

### Changed

- Version aligned to 1.6.7 for the unified release. No functional changes to
  this crate; the release was driven by autorip (per-webhook event selection,
  a progress bar per moved artifact, and move-queue / webhook-error fixes —
  see the autorip 1.6.7 notes).

## [1.6.6] — 2026-08-20

### Changed

- Version aligned to 1.6.6 for the unified release. No functional changes
  to this crate; the release was driven by autorip (webhooks may now target
  private/LAN addresses — see the autorip 1.6.6 notes).

## [1.6.5] — 2026-08-20

### Security

- **A rip could write sectors the drive never delivered into your disc image
  and still exit clean.** Three read sites reused one buffer, shipped a
  fixed-length slice of it downstream, and ignored the byte count the read
  returned — so a source that answered "OK" with a short transfer would leave
  the tail of the *previous* sector inside the ISO and record the range as
  Finished, a success exit over somebody else's data. Reads are now checked
  against the length requested: a short read is treated as a failed read, the
  range stays bad and is retried, and nothing partial is ever committed as
  good.

### Fixed

- **An ISO backup of a disc whose movie was untouched could be flagged
  seriously damaged.** For an ISO rip the damage gate counts every unreadable
  byte on the whole disc, which is correct — but that whole-disc figure was
  then scaled against the main title's size and runtime, so damage sitting
  entirely in menus, trailers, or a bonus feature came back as seconds of lost
  *feature* playback. One bad off-title sector could report over a minute of
  loss and push an intact movie past the threshold where it is badged Serious.
  The playback-loss figure is now always measured against the main title's own
  extents, whatever the deliverable, so off-title damage no longer inflates it.

- **A disc where every read failed could report itself as fully recovered.**
  The live progress accounting let read positions count as recovered bytes, so
  a rip that salvaged nothing still showed a clean, complete result. Recovered,
  pending, retryable, and unreadable bytes now partition the disc so every byte
  lands in exactly one bucket, and the reported bad-sector count and truncated
  bad-range list no longer silently under-report a heavily damaged disc. A
  mapfile that fails to load is now reported as Unknown rather than Converged.

- **Cancelling a rip could throw away sectors the drive had just spent minutes
  recovering.** A Stop request could discard an in-flight recovered span
  instead of handing it off, and could hang on a stalled teardown. Stop now
  preserves already-recovered work, bounds the teardown so it lands promptly,
  and is honoured between the two long deep-read passes that previously ran
  back to back with no cancellation check.

- **A corrupt mapfile was silently skipped instead of refused.** A malformed
  identity header or a truncated data line now fails loudly rather than being
  quietly ignored, and a resume refuses when the mapfile's recorded disc total
  disagrees with the disc in the drive, so a stale or mismatched mapfile can no
  longer be trusted into a bad recovery.

### Changed

- **Hardened several latent traps that logged nothing when they fired.** A
  zero-length recovery span is now refused as a failed read in release builds
  too (previously only caught in debug, where it could otherwise mark a
  never-read span as recovered); the playback-loss helper now derives its
  divisor from the same title it scopes damage to, so the two cannot drift
  apart; and a consumer close() failure on an already-failing pass is now
  logged, since it is the one signal that the mapfile on disk may be
  incomplete.

## [1.6.4] — 2026-08-15

### Fixed

- **A power-cycle-recoverable drive wedge was written off as permanent data
  loss.** A patch pass killed by a USB-bridge transport fault was treated as a
  completed pass, and the end-of-recovery step then marked every surviving range
  — including ones the wedged pass never reached — permanently unreadable, so a
  re-run skipped them for good. A wedged pass now returns partial and reports
  itself as wedged (distinct from a user pressing Stop), so the recovery can be
  resumed after a power cycle.

- **A rip cancelled seconds in no longer reports a healthy disc as seriously
  damaged.** The damage score folded in the un-attempted remainder ahead of the
  read head, scoring tens of millions of "bad" sectors on a disc nobody had read
  yet. The score now counts only genuinely unreadable bytes; outstanding work
  merely withholds the "Clean" badge rather than inventing damage.

## [1.6.3] — 2026-08-10

### Changed

- **No functional change.** This crate ships alongside the rest of freemkv at a
  matching version. Its build and release checks were updated; ripping behaviour
  is untouched.

## [1.6.2] — 2026-08-08

Version sync with the workspace. No functional change in this crate.

## [1.6.1] — 2026-08-07

Version sync with the workspace. No functional change in this crate.

## [1.6.0] — 2026-08-03

Initial release. `freemkv-engine` is the shared rip-orchestration layer between
`libfreemkv` (SCSI, parse, decrypt, mux highway, raw reads) and the front-ends
(the `freemkv` CLI, autorip, and a future desktop UI). It owns freemkv's
recovery *strategy* and the rip *orchestration* that used to live duplicated in
the consumers.

### Added

- **Recovery strategy**, relocated from libfreemkv: the sweep and patch passes,
  the retry-decision state machine, mapfile bookkeeping, damage classification,
  and the multipass sweep → patch → abort-on-loss loop (`multipass_rip`, with
  the `abort_on_lost_secs` gate).
- **Rip orchestration**: `run_titles` / `decide_title` (the single multi-title
  loop policy — fail-fast on a disc-level no-key, Ctrl-C = full stop, skip an
  empty/uncrackable non-feature title), `mux_title`, `resolve_selection`.
- **The `Sink` seam** — the one engine→front-end interface (log / progress /
  title_opened / completed / should_cancel), so nothing in the engine prints
  and cancellation is one bit.
- **`Job` / `preflight` / `resolve_keys`** — the front-end's request as pure
  data, a validate-without-executing check, and key-resolution status as data.
  `resolve_keys` reports `resolved` only when there is real key material
  (non-empty unit keys or a VUK), so a VID-only placeholder scan
  (`KeyOrigin::ExternalUk`, empty unit keys) reads as unresolved rather than
  falsely "resolved"; `ExternalUk` is summarized `resolved-external` (it is
  source-agnostic — not necessarily online).
- **Mapfile-backed reporting helpers** for front-ends: `Mapfile` / `SectorStatus`
  / `MapStats`, `bytes_bad_in_title_from_mapfile` (bad bytes in a title from a
  mapfile path), and `progress_snapshot_from_mapfile` (a one-shot
  `PassProgress` for the pass-boundary paint / done-card). `DamageSeverity` is
  owned here alongside `classify_damage`.
- **Stream selection policy**: `StreamChoice` / `StreamFilter` on the `Job` and
  `resolve_stream_selection` (language tags → the library's PID selection, via
  isolang).

See `USING_THE_ENGINE.md` for the integration guide.
