# Using `freemkv-engine`

The engine sits between the format and drive crates of
[libfreemkv](https://github.com/freemkv/libfreemkv) and a front end. You describe a rip as a
`Plan`, give it a `Sink` for progress and Cancel, and get a `Report` back. The freemkv command
line, desktop app and server all work this way.

```rust
use freemkv_engine::{KeyParamsData, NoopSink, Plan, Report, run};

let plan = Plan {
    source: "iso:///discs/film.iso".into(),
    dest: "mkv:///films/film.mkv".into(),
    keys: KeyParamsData { keydb_path: Some("/keys/keydb.cfg".into()), ..Default::default() },
    ..Plan::default()                        // the main title, every stream, decrypted
};
if let Report::Title { outcome } = run(&plan, &NoopSink)? {
    println!("{} bytes, complete: {}", outcome.bytes_written, outcome.completed);
}
```

## Adding it to a project

The freemkv crates are not on crates.io. Depend on them by git tag, in the manifest at the root of
your own workspace; Cargo ignores a `[patch]` anywhere else. Replace `v1.9.X` with the tag of the
release you use, the same for every entry. Rust 1.88 or later.

```toml
[dependencies]
freemkv-engine = "1.9"

[patch.crates-io]
freemkv-engine     = { git = "https://github.com/freemkv/freemkv-engine",     tag = "v1.9.X" }
freemkv-keysources = { git = "https://github.com/freemkv/freemkv-keysources", tag = "v1.9.X" }
freemkv-unlock     = { git = "https://github.com/freemkv/freemkv-unlock",     tag = "v1.9.X" }
libfreemkv         = { git = "https://github.com/freemkv/libfreemkv",         tag = "v1.9.X" }
freemkv-aacs       = { git = "https://github.com/freemkv/libfreemkv",         tag = "v1.9.X" }
freemkv-css        = { git = "https://github.com/freemkv/libfreemkv",         tag = "v1.9.X" }
freemkv-drive      = { git = "https://github.com/freemkv/libfreemkv",         tag = "v1.9.X" }
freemkv-menus      = { git = "https://github.com/freemkv/libfreemkv",         tag = "v1.9.X" }
freemkv-mkv        = { git = "https://github.com/freemkv/libfreemkv",         tag = "v1.9.X" }
freemkv-mp4        = { git = "https://github.com/freemkv/libfreemkv",         tag = "v1.9.X" }
freemkv-mpeg       = { git = "https://github.com/freemkv/libfreemkv",         tag = "v1.9.X" }
freemkv-packetizer = { git = "https://github.com/freemkv/libfreemkv",         tag = "v1.9.X" }
freemkv-titles     = { git = "https://github.com/freemkv/libfreemkv",         tag = "v1.9.X" }
freemkv-udf        = { git = "https://github.com/freemkv/libfreemkv",         tag = "v1.9.X" }
```

What `libfreemkv` offered, `freemkv_engine` offers under the same names: `Disc`, `DiscTitle`,
`DiscSession`, `KeyRing`, `mux_url`, `parse_url`, `Halt`, `Error` and the rest.

## The plan

| Field | Meaning |
|---|---|
| `source` | `disc://` (any drive) or `disc:///dev/sr0`, `iso://`, `dir://`, or a file such as `m2ts://` |
| `dest` | Decides what is written, see below |
| `titles` | `Selection`: `MainMovie` (default), `All`, `Longest`, `Titles(vec![0, 2])` (0-based), `Episodes` |
| `streams` | `StreamChoice`: audio and subtitles to keep, by language or position; forced subtitles apart |
| `raw` | Keep the encryption. No key is looked up |
| `multipass` | Image only: skip bad sectors first, then return to them |
| `keys` | Where keys are looked up: a keydb file, a key service, or both |
| `force` | Folder only: write into a folder that is not empty |

`plan.output()` tells what a plan writes:

| `dest` | `Output` | `Report` |
|---|---|---|
| `iso://` | `Image`: the whole disc as an image | `Image` |
| `null://` from a drive | `Image` with `null`: a read test | `Image` |
| `dir://` | `Tree`: the decrypted files | `Tree` |
| `mkv://`, `mp4://`, `m2ts://`, … | `Titles` | `Title` |

A title run writes **one** title, and the file is finished only when `outcome.completed` is true: after
a Stop it is not. A plan that names several titles is refused; see [Several titles](#several-titles).

## What you already have: `RunWith`

`run` opens the source and looks up the keys itself. `run_with` takes what you already hold:

| Field | Use |
|---|---|
| `held` | An opened source: `Held::Session` or `Held::Title` for a title run, `Held::Disc` or `Held::Host` for an image or folder |
| `keys` | The rip's `KeyRing`. A held source is read with this ring only: without it, a run that decrypts an AACS disc is refused (E7022) |
| `sources` | Key sources to ask instead of `plan.keys` |
| `title` | A title run's streams as PIDs, its default audio language, and whether read errors are skipped |
| `passes` | An image run's recovery: `MultipassOpts` |
| `scope` | The sectors an image run reads, from `mkv_staging_scope` |
| `locked` | You hold the image's `ArtifactLock` |
| `halt` | Your own stop token, beside `Sink::should_cancel` |
| `events` | Your own listener for the events of reading and converting |

Open and scan once, show the disc, then hand it over:

```rust
// An image or a folder.
let (disc, mut reader) = scan_image(&ImageSource::from_path(path))?;

// A drive. The key sources may supply the host certificate the drive asks for.
let mut session = open_scan_from(target, plan.keys.sources(), plan.raw, &halt, &Liveness::new())?;
let disc = session.disc().ok_or(Error::NoStreams)?;

// Its keys, once, before anything is written. An error here refuses the rip: show its code.
let sources = key_source_factory(&plan.keys.params());
let scope = keys::rip_scope(&disc, &titles, keys::RipOutput::Streams);
let ring = keys::resolve_for_rip(&disc, &mut *reader, scope, &sources, None, Some(&halt))?;
```

Keys stay in memory. `keys::key_status(&disc, &ring)` says whether they open the disc.

## Progress and Cancel: `Sink`

The engine never prints. Everything goes to the `Sink`, whose methods all do nothing by default:

```rust
impl Sink for Ui {
    fn log(&self, level: Level, msg: &str) { /* a line for your log, in English */ }
    fn progress(&self, p: &Progress) { /* often: keep it cheap */ }
    fn event(&self, e: &Event<'_>) {
        match e {
            Event::SourceOpened { disc, .. } => { /* the scanned disc */ }
            Event::TitleDone { idx, result, .. } => { /* one title ended */ }
            _ => {}                          // more may be added
        }
    }
    fn should_cancel(&self) -> bool { self.cancel.load(Ordering::Relaxed) }
}
```

- Calls come from the rip thread and from the engine's own threads, sometimes at once. Run the
  engine on a worker thread and hand over to your UI thread yourself.
- `p.pass` is a fixed key for you to translate: `sweep`, `patch-scrape`, `patch-trim`, `mux`,
  `sync`, `verify`, `extract`.
- Show `p.speed_bps` and `p.eta_secs` as they are. Do not work them out from the byte counts.
- `event` also brings the key lookup (`Keys`), the recovery passes (`Pass`, `Recovery`) and the
  moment an output is opened (`OutputOpened`).
- `completed` is never called. Use the value a run returns.

## Can it run: `preflight`

`preflight(&disc, &job)` answers whether a rip can start, without touching a drive or a file. Ask it
whenever the user changes the selection. `Job` describes the rip to it: `Job::new(source, dest)`,
then `with_selection`, `with_streams`, `with_keys` and the field `raw`.

`Preflight::Blocked` lists `Reason`s. Translate every `key`; `detail` is a value, never a sentence.

| `key` | Meaning | `detail` |
|---|---|---|
| `no-titles` | The scan found no titles | |
| `empty-selection` | The selection names no title | |
| `title-out-of-range` | There is no such title | the index |
| `language-unmatched` | No chosen title has a track in the languages asked for | `audio`, `subtitle` or `subtitle_forced` |
| `unknown-language` | This is not a language | the tag as given |
| `stream-index-out-of-range` | There is no such track | `title:class:requested:count`, from 1 |
| `encrypted-no-key` | The disc is encrypted and no key opens it | |
| `selection-review-required` | The disc does not say which titles are meant | the reason's key |

Image, folder and read-test jobs ignore the stream and episode choice. A raw `dir://` job is not
checked; the run refuses it.

## Choosing titles

`resolve_selection(&disc, &selection, &audio, presentation)` turns a `Selection` into 0-based
indices. Before a rip, keep the indices you showed and pass them on as `Selection::Titles`. For a
list that follows the user's settings, keep a `SelectionModel::from_titles(&disc.titles)`.

- **`MainMovie`** is title 0, unless another cut of the same film has more of the wanted languages:
  those of `presentation`, else of the audio choice. It never needs a review. A cut counts as the
  same film when the content it shares with title 0 is in the same order and more than half of each.
- **`Episodes`** needs a disc that lists its episodes, in a play-all title or a DVD menu. Otherwise
  it returns `SelectionReview`, with `candidates` to show. Ask the user; do not rip the candidates.
  A list of parts does not prove a TV disc, so use `Episodes` only when the user says it is one.
- Languages match by name or by any ISO 639 code. Where no track has the exact code, a general
  language and its specific ones match (`no` and `nob`, `zh` and `yue`).

## Several titles

`run_titles` owns the loop. It stops at a missing key, a Stop or a failure, and skips empty stubs
unless the user named the titles (`explicit`). Give it one run per title:

```rust
let outcome = run_titles(&indices, explicit, &sink, |idx| {
    let plan = Plan { titles: Selection::Titles(vec![idx]), dest: url_of(idx), ..plan.clone() };
    let with = RunWith { keys: Some(ring.clone()), ..RunWith::default() };
    match run_with(&plan, with, &sink)? {
        Report::Title { outcome } if outcome.completed => Ok(()),
        Report::Title { outcome } if outcome.halted => Err(Error::Halted.into()),
        _ => Err(Error::MuxIncomplete { title: idx + 1 }.into()),
    }
});
```

`RipOutcome::Ok { titles_written: 0 }` is not a rip: nothing was written. `run_episodes` goes on
after an episode that fails. To write many titles of one image, `open_image_with` and
`mux_image_titles` open it once.

## Damaged discs

Read the disc into an image, over several passes, then write the titles from it:

```rust
let scope = mkv_staging_scope(&disc, &mut *reader, &indices, keep_image)?;
let plan = Plan { dest: "iso:///staging/film.iso".into(), raw: true, multipass: true,
                  titles: Selection::Titles(indices.clone()), ..plan };
let with = RunWith {
    held: Some(Held::Disc { disc: &disc, reader: &mut *reader }),
    passes: Some(MultipassOpts { max_passes: 5, abort_on_lost_secs: 30, ..Default::default() }),
    scope: scope.as_deref(),
    ..RunWith::default()
};
let Report::Image { recovery: Some(mp), .. } = run_with(&plan, with, &sink)? else { … };
```

A mapfile beside the image records what was read, so a later run goes on where this one ended.
With a `scope`, only the sectors those titles need are read, and the image is not a whole disc:
delete it after the titles are written. Set `is_iso_output` when the image itself is the result; then
no loss is accepted.

| `MultipassResult` | Meaning |
|---|---|
| `mp.complete` | Everything was read and decrypted. The only test for "done" |
| `mp.halted` | The user stopped it. Run again to go on |
| `mp.wedged` | The drive stopped answering. Ask for a power cycle, then run again |
| `mp.aborted_for_loss` | More was lost than `abort_on_lost_secs` allows |
| `mp.main_lost_ms` | Playback lost in the chosen titles. NaN: it cannot be timed |
| `mp.lost_bytes` | The bytes behind that verdict |
| `mp.severity` | The same as a badge: `Clean`, `Cosmetic`, `Moderate`, `Serious` |
| `mp.good_bytes`, `mp.pending_bytes`, `mp.unreadable_bytes` | Read, still to retry, given up |
| `mp.passes` | How many passes ran |

The chosen titles can be whole although `mp.complete` is false, when the damage lies elsewhere:
`mp.lost_bytes == 0`, `mp.main_lost_ms == 0.0`, the run was not halted, wedged
or aborted, and `ensure_titles_staged(path, &disc, &indices)` passes. Call `ensure_whole_image(path)`
before you treat an image as a whole disc. Title runs and remuxes check this themselves.

A program that schedules the passes itself, as the freemkv server does, has `plan_passes`,
`Mapfile`, `patch_pass_decision`, `loss_verdict`, `classify_damage` and a `PassHost` for
`Held::Host`, which is called between the passes.

## Replacing a file in a library

`remux_iso(&RemuxJob { .. }, &key_params, &sink)` writes one title of an image to
`<target>.partial`, checks the result, and only then puts it in place. Without `replace`, an
existing target is refused. On a file system that cannot rename without replacing, the finished file
stays beside the target and the run fails with E5000; `RemuxUnpublished::of(&err)` names the file.

## Errors

`freemkv_engine::Result` carries `Error`, which has a numeric `code()` and no English text; translate
the code. `remux_iso` returns an `io::Error`; `error_code(&e)` finds the code in it, and is `None` for
an error of the operating system. Never compare error texts.

## Sleep

The computer does not go to sleep while the engine works. Hold a `KeepAwake::acquire()` to cover the
time between two calls as well. Linux needs `systemd-inhibit` or `elogind-inhibit`.

## Environment variables

- `FREEMKV_PATCH_FLAT`: any value but `0` tries every way of reading on each bad range, in one
  round, instead of in stages.
- `FREEMKV_PATCH_FLAT_BUDGET`: seconds for each of them, 12 by default.
