use super::*;

#[test]
fn keydb_before_online() {
    let p = KeyParams {
        keydb_path: Some("keydb.cfg".into()),
        key_url: Some("https://8.8.8.8/keys".into()),
        key_auth: None,
        online_only: false,
    };
    let s = key_sources(&p);
    assert_eq!(s.len(), 2);
    assert_eq!(s[0].label(), "keydb", "local keydb is tried first");
    assert_eq!(s[1].label(), "online", "online service is the fallback");
}

#[test]
fn keydb_only_when_no_url() {
    let p = KeyParams {
        keydb_path: Some("keydb.cfg".into()),
        key_url: None,
        key_auth: None,
        online_only: false,
    };
    let s = key_sources(&p);
    assert_eq!(s.len(), 1);
    assert_eq!(s[0].label(), "keydb");
}

#[test]
fn online_only_drops_the_keydb_source() {
    let p = KeyParams {
        keydb_path: Some("keydb.cfg".into()),
        key_url: Some("https://8.8.8.8/keys".into()),
        key_auth: None,
        online_only: true,
    };
    let s = key_sources(&p);
    assert_eq!(s.len(), 1);
    assert_eq!(s[0].label(), "online", "online_only drops the local keydb");
}

#[test]
fn no_keydb_path_means_no_local_source() {
    // A `None` keydb_path (the shell decided to omit it) yields no local
    // source even though `online_only` is false — the shell's fallback
    // policy, not this module's, decides whether that ever happens.
    let p = KeyParams {
        keydb_path: None,
        key_url: None,
        key_auth: None,
        online_only: false,
    };
    assert!(key_sources(&p).is_empty());
}

#[test]
fn ssrf_rejected_url_is_dropped() {
    // Unspecified/class-E endpoints fail `validate_keyserver_url` and must
    // not be added as a source; the keydb (if any) still applies.
    let p = KeyParams {
        keydb_path: Some("keydb.cfg".into()),
        key_url: Some("http://0.0.0.0/latest/meta-data".into()),
        key_auth: None,
        online_only: false,
    };
    let s = key_sources(&p);
    assert_eq!(s.len(), 1, "rejected url dropped; keydb remains");
    assert_eq!(s[0].label(), "keydb");

    let p_url_only = KeyParams {
        keydb_path: None,
        key_url: Some("https://240.0.0.1:8443/keys".into()),
        key_auth: None,
        online_only: false,
    };
    assert!(
        key_sources(&p_url_only).is_empty(),
        "invalid-address url-only must yield zero sources"
    );
}

#[test]
fn won_source_is_the_source_that_resolved() {
    use libfreemkv::aacs::trace::{KeyNode, KeyOutcome, KeyStep, ResolutionTrace};

    let trace = ResolutionTrace {
        unlock: Vec::new(),
        keys: vec![
            KeyStep {
                who: "keydb".to_string(),
                path: vec![KeyNode::NoEntry],
                outcome: KeyOutcome::NoKey,
                matched_entry: None,
                store_entries: None,
            },
            KeyStep {
                who: "online".to_string(),
                path: vec![KeyNode::MatchedDisc, KeyNode::FoundUnitKeys],
                outcome: KeyOutcome::Resolved,
                matched_entry: None,
                store_entries: None,
            },
        ],
    };
    assert_eq!(won_source(&trace), Some("online".to_string()));
}

#[test]
fn won_source_none_when_nothing_resolved() {
    use libfreemkv::aacs::trace::{KeyNode, KeyOutcome, KeyStep, ResolutionTrace};

    let trace = ResolutionTrace {
        unlock: Vec::new(),
        keys: vec![KeyStep {
            who: "keydb".to_string(),
            path: vec![KeyNode::NoEntry],
            outcome: KeyOutcome::NoKey,
            matched_entry: None,
            store_entries: None,
        }],
    };
    assert_eq!(won_source(&trace), None);
}

// ── KU-E1: the front door (KU §3.2) ─────────────────────────────────────

use crate::test_fixtures::{Answer, Calls, K1, K2, bd_image, factory};
use libfreemkv::keys::{DecryptStatus, KeyRing, KeyScope};

/// EK5 (KU §2.5): MKV/M2TS/MP4/… → `Titles(selected)`, a plain rip `Titles([main])`;
/// decrypted ISO or folder → `WholeDisc`; raw copy → `None` (no key call).
#[test]
fn rip_scope_table() {
    let fx = bd_image(&[Some(K1), Some(K2)], 2);
    let d = &fx.disc;
    assert_eq!(
        rip_scope(d, &[1], RipOutput::Streams),
        KeyScope::Titles(vec![1])
    );
    assert_eq!(
        rip_scope(d, &[0, 1], RipOutput::Streams),
        KeyScope::Titles(vec![0, 1])
    );
    assert_eq!(
        rip_scope(d, &[], RipOutput::Streams),
        KeyScope::Titles(vec![0]),
        "a plain rip is Titles([main])"
    );
    assert_eq!(
        rip_scope(d, &[1], RipOutput::DecryptedImage),
        KeyScope::WholeDisc
    );
    assert_eq!(rip_scope(d, &[1], RipOutput::RawImage), KeyScope::None);
}

/// EK6 (J10): a key-service URL whose host may not resolve yet keeps the online source
/// (the build does no lookup; resolve retries it, J13); a permanently rejected one is
/// still dropped. No test here depends on the machine's resolver.
#[test]
fn transient_url_keeps_online_source() {
    let p = KeyParams {
        keydb_path: Some("keydb.cfg".into()),
        key_url: Some("https://keys.freemkv-ku-e1.test/keys".into()),
        key_auth: None,
        online_only: false,
    };
    assert!(key_url_rejection(&p).is_none(), "passes without a lookup");
    let labels: Vec<&str> = key_source_factory(&p)().iter().map(|s| s.label()).collect();
    assert_eq!(labels, ["keydb", "online"], "the online source is kept");
    let invalid = KeyParams {
        key_url: Some("https://240.0.0.1:8443/keys".into()),
        ..p
    };
    let labels: Vec<&str> = key_source_factory(&invalid)()
        .iter()
        .map(|s| s.label())
        .collect();
    assert_eq!(labels, ["keydb"], "a permanent rejection still drops it");
}

/// A key_url the static check rejects is dropped from the sources, and
/// `key_url_rejection` says so (typed, no DNS); one that passes is kept.
#[test]
fn a_dropped_key_url_says_why() {
    let url = |u: &str| KeyParams {
        key_url: Some(u.into()),
        ..Default::default()
    };
    for bad in ["http://keys.example.test/k", "https://240.0.0.1/k"] {
        let rejected = key_url_rejection(&url(bad)).expect(bad);
        assert!(!rejected.is_temporary(), "{bad}");
        assert!(key_sources(&url(bad)).is_empty(), "{bad}");
    }
    let ok = url("https://keys.example.test/k");
    assert!(key_url_rejection(&ok).is_none());
    assert_eq!(key_sources(&ok).len(), 1);
    assert!(key_url_rejection(&KeyParams::default()).is_none());
}

/// Stop rule (stall-based only; Stop can interrupt every wait): a factory build has no
/// Halt, so it does no DNS lookup. keysources' static check drops a URL that is wrong
/// without one; the host lookup runs at the first query.
#[test]
fn a_factory_build_does_no_dns_lookup() {
    // A host name is kept without resolving it; the lookup happens at the first query.
    let resolves_to_loopback = KeyParams {
        key_url: Some("https://localhost/keys".into()),
        ..Default::default()
    };
    let labels: Vec<&str> = key_source_factory(&resolves_to_loopback)()
        .iter()
        .map(|s| s.label())
        .collect();
    assert_eq!(labels, ["online"], "no lookup at build time");
    let blocked = KeyParams {
        key_url: Some("https://240.0.0.1/keys".into()),
        ..Default::default()
    };
    assert!(
        key_source_factory(&blocked)().is_empty(),
        "a literal non-public address"
    );
}

/// KU §2.3 via the engine's one front door: one resolve over the scope, the set keys it,
/// and the factory is released (LK7): nothing can ask a source after it returns.
#[test]
fn resolve_for_rip_resolves_once_and_keeps_no_source() {
    let fx = bd_image(&[Some(K1), Some(K2)], 2);
    let calls = Calls::default();
    let f = factory(&[(Answer::Online, &[K1, K2])], &calls);
    let set = resolve_for_rip(
        &fx.disc,
        &mut fx.source(),
        KeyScope::Titles(vec![0, 1]),
        &f,
        None,
        None,
    )
    .unwrap();
    assert_eq!(calls.len(), 2, "one request per key group");
    assert!(set.covers(&KeyScope::Titles(vec![0, 1])));
    assert_eq!(set.status().proven, 2);
    assert_eq!(std::sync::Arc::strong_count(&f), 1, "no factory retained");
    assert!(matches!(key_status(&fx.disc, &set), DecryptStatus::Ready));
}

/// KU §2.5 raw copy: `KeyScope::None` makes no key-source call at all.
#[test]
fn resolve_for_rip_raw_scope_asks_nothing() {
    let fx = bd_image(&[Some(K1)], 1);
    let calls = Calls::default();
    let f = factory(&[(Answer::Keydb, &[K1])], &calls);
    let set = resolve_for_rip(&fx.disc, &mut fx.source(), KeyScope::None, &f, None, None).unwrap();
    assert_eq!(calls.len(), 0);
    assert!(set.status().proven == 0);
}

/// 1.8.0: a loose clip outside any disc folder has nowhere to look keys up: no set, no
/// source asked (an encrypted clip then refuses E7022 in `input()`).
#[test]
fn a_loose_clip_with_no_disc_folder_asks_nothing() {
    let dir = std::env::temp_dir().join(format!("fe-loose-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let clip = dir.join("00001.m2ts");
    std::fs::write(&clip, b"").unwrap();
    let calls = Calls::default();
    let f = factory(&[(Answer::Keydb, &[K1])], &calls);
    let (set, _) = resolve_loose_clip(&clip, &f, None);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(set.unwrap().is_none());
    assert_eq!(calls.len(), 0);
}

/// 1.8.0: a clip in an encrypted disc folder (which `dir://` refuses, E9063) gets the
/// folder's keys; a decrypted folder that kept `AACS/` asks nothing.
#[test]
fn a_loose_clip_gets_its_encrypted_disc_folder_keys() {
    let dir = std::env::temp_dir().join(format!("fe-loose-enc-{}", std::process::id()));
    let enc = bd_image(&[Some(K1)], 1).write_folder(&dir.join("enc"));
    let clear = bd_image(&[None], 1).write_folder(&dir.join("clear"));
    let calls = Calls::default();
    let f = factory(&[(Answer::Keydb, &[K1])], &calls);
    let (clear_set, _) = resolve_loose_clip(&clear, &f, None);
    let asked_for_clear = calls.len();
    let (set, _) = resolve_loose_clip(&enc, &f, None);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(clear_set.unwrap().is_none());
    assert_eq!(asked_for_clear, 0);
    assert!(set.unwrap().is_some_and(|s| s.is_aacs()));
    assert!(calls.len() > 0);
}

/// KU §2.3 step 13: Stop before the resolve builds no set and asks nothing.
#[test]
fn resolve_for_rip_honours_halt() {
    let fx = bd_image(&[Some(K1)], 1);
    let calls = Calls::default();
    let f = factory(&[(Answer::Online, &[K1])], &calls);
    let halt = libfreemkv::Halt::new();
    halt.cancel();
    let r = resolve_for_rip(
        &fx.disc,
        &mut fx.source(),
        KeyScope::Titles(vec![0]),
        &f,
        None,
        Some(&halt),
    );
    assert!(matches!(r, Err(libfreemkv::Error::Halted)), "{r:?}");
    assert_eq!(calls.len(), 0);
}

// A source that reports each chunk it moves on the op's progress (§2.7, T29).
struct Trickle;
impl libfreemkv::KeySource for Trickle {
    fn get_unit_keys(
        &self,
        ctx: &dyn libfreemkv::keysource::ResolveCtx,
    ) -> libfreemkv::Result<Vec<libfreemkv::aacs::UnitKey>> {
        if let Some(p) = ctx.progress() {
            p.bump();
        }
        Ok(Vec::new())
    }
}

/// Stop design v5 §4.3, "The open token": its `Progress` is threaded "into the up-front
/// resolution (`ResolveCtx::halt()` and `ResolveCtx::progress()`)". Per spec.
#[test]
fn resolve_for_rip_observed_hands_the_progress_to_each_source() {
    let fx = bd_image(&[Some(K1)], 1);
    let f: libfreemkv::KeySourceFactory =
        std::sync::Arc::new(|| vec![Box::new(Trickle) as Box<dyn libfreemkv::KeySource>]);
    let progress = libfreemkv::halt::Liveness::new();
    let (_, _) = resolve_for_rip_observed(
        &fx.disc,
        &mut fx.source(),
        KeyScope::Titles(vec![0]),
        &f,
        None,
        None,
        &progress,
    );
    assert!(progress.get() > 0, "no source saw the open's progress");
}

/// A seed set (e.g. from `info` / the GUI open) joins the pool first: a second resolve
/// over what it already proves asks no online source (KU §2.3 step 11).
#[test]
fn resolve_for_rip_seed_is_not_asked_again() {
    let fx = bd_image(&[Some(K1), Some(K2)], 2);
    let calls = Calls::default();
    let f = factory(&[(Answer::Online, &[K1, K2])], &calls);
    let scope = KeyScope::Titles(vec![0, 1]);
    let seed = resolve_for_rip(&fx.disc, &mut fx.source(), scope.clone(), &f, None, None).unwrap();
    let before = calls.len();
    let set = resolve_for_rip(&fx.disc, &mut fx.source(), scope, &f, Some(&seed), None).unwrap();
    assert_eq!(calls.len(), before, "the seed's keys open every piece");
    assert_eq!(set.status().proven, 2);
}

/// `key_status` (KU §12.2 `Ready | Missing | ForensicPending`) reads the set, never the
/// disc-banked keys; a clear disc is `NotEncrypted`.
#[test]
fn key_status_reads_the_set() {
    let fx = bd_image(&[Some(K1)], 1);
    assert!(matches!(
        key_status(&fx.disc, &KeyRing::none()),
        DecryptStatus::AacsKeysMissing(_)
    ));
    let mut clear = bd_image(&[None], 1).disc;
    clear.aacs = None;
    clear.encrypted = false;
    assert!(matches!(
        key_status(&clear, &KeyRing::none()),
        DecryptStatus::NotEncrypted
    ));
}

// A plain rip scopes its keys to the main title alone, even when another cut exists; a disc
// with no titles scopes none.
#[test]
fn a_plain_rip_scopes_keys_to_the_main_title() {
    let d = crate::test_fixtures::disc_of(crate::test_fixtures::branch_titles());
    assert_eq!(
        rip_scope(&d, &[], RipOutput::Streams),
        KeyScope::Titles(vec![0])
    );
    let empty = crate::test_fixtures::disc_of(Vec::new());
    assert_eq!(
        rip_scope(&empty, &[], RipOutput::Streams),
        KeyScope::Titles(vec![])
    );
}

// `covers_scope`: this disc's set, covering the scope, and AACS keys for an AACS disc's
// titles; no scope needs no AACS key.
#[test]
fn covers_scope_needs_this_discs_aacs_set_over_the_scope() {
    let fx = bd_image(&[Some(K1), Some(K2)], 2);
    let calls = Calls::default();
    let f = factory(&[(Answer::Online, &[K1, K2])], &calls);
    let main = KeyScope::Titles(vec![0]);
    let set = resolve_for_rip(&fx.disc, &mut fx.source(), main.clone(), &f, None, None).unwrap();
    assert!(covers_scope(&set, &fx.disc, &main));
    assert!(!covers_scope(&set, &fx.disc, &KeyScope::Titles(vec![0, 1])));
    assert!(!covers_scope(&KeyRing::none(), &fx.disc, &main));
    let other = bd_image(&[Some(K1)], 1);
    assert_ne!(other.disc.media_id(), fx.disc.media_id());
    assert!(!covers_scope(&set, &other.disc, &main));
    let old = |s: &KeyRing, d: &libfreemkv::Disc, sc: &KeyScope| {
        let aacs_titles = d.aacs.is_some() && *sc != KeyScope::None;
        s.is_for(&d.media_id()) && s.covers(sc) && (s.is_aacs() || !aacs_titles)
    };
    let mut clear = bd_image(&[None], 1).disc;
    clear.aacs = None;
    clear.encrypted = false;
    for d in [&fx.disc, &other.disc, &clear] {
        for s in [&set, &KeyRing::none()] {
            for sc in [&main, &KeyScope::None, &KeyScope::WholeDisc] {
                assert_eq!(covers_scope(s, d, sc), old(s, d, sc), "{sc:?}");
            }
        }
    }
}

#[test]
fn drive_credentials_reads_the_keydb_host_certificate() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("keydb.cfg");
    assert!(
        drive_credentials(&path).is_none(),
        "no keydb, no credentials"
    );
    std::fs::write(&path, "| DK | DEVICE_KEY 0x00\n").unwrap();
    assert!(
        drive_credentials(&path).is_none(),
        "a keydb without HC rows"
    );
    let hc = format!(
        "| HC | HOST_PRIV_KEY 0x{} | HOST_CERT 0x{}\n",
        "00".repeat(20),
        "00".repeat(92)
    );
    std::fs::write(&path, hc).unwrap();
    let creds = drive_credentials(&path).expect("the HC row");
    assert_eq!(creds.host_certs.len(), 1);
}

// A Stop ends the read of a keydb pipe nothing writes to; the caller's scan then ends `Halted`.
#[cfg(unix)]
#[test]
fn a_stop_ends_the_host_certificate_read_of_a_pipe_keydb() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("keydb.cfg");
    let made = std::process::Command::new("mkfifo").arg(&path).status();
    assert!(made.expect("mkfifo").success());
    let halt = libfreemkv::Halt::new();
    let (tx, rx) = std::sync::mpsc::channel();
    let (read, under) = (path.clone(), halt.clone());
    std::thread::spawn(move || {
        let _ = tx.send(drive_credentials_with(&read, &under).is_none());
    });
    let waited = rx.recv_timeout(std::time::Duration::from_millis(100));
    assert!(waited.is_err(), "the read waits for the pipe's writer");
    halt.cancel();
    let none = rx.recv_timeout(std::time::Duration::from_secs(10));
    assert_eq!(none, Ok(true), "the Stop ends the read");
}

// A loose clip's disc-folder scan runs under the run's Stop: a Stop raised before it scans
// nothing and ends `Halted`, never "no keys" (which would read the clip keyless).
#[test]
fn a_loose_clip_scan_honours_the_stop() {
    let dir = tempfile::tempdir().unwrap();
    let clip = bd_image(&[Some(K1)], 1).write_folder(&dir.path().join("enc"));
    let calls = Calls::default();
    let f = factory(&[(Answer::Keydb, &[K1])], &calls);
    let scans = std::rc::Rc::new(std::cell::Cell::new(0));
    let seen = scans.clone();
    crate::image::scan_hook::set(move |_| seen.set(seen.get() + 1));
    let halt = libfreemkv::Halt::new();
    halt.cancel();
    let (set, _) = resolve_loose_clip(&clip, &f, Some(&halt));
    crate::image::scan_hook::clear();
    assert!(matches!(set, Err(libfreemkv::Error::Halted)), "{set:?}");
    assert_eq!(scans.get(), 0, "the stopped scan does no work");
    assert_eq!(calls.len(), 0);
}

#[derive(Clone, Default)]
struct LogBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
impl std::io::Write for LogBuf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// The text `f` logs on this thread.
fn logged(f: impl FnOnce()) -> String {
    use tracing_subscriber::layer::SubscriberExt as _;
    // A second live dispatcher keeps callsite interest from being cached as `never`.
    let _second = tracing::Dispatch::new(tracing_subscriber::registry());
    let buf = LogBuf::default();
    let sink = buf.clone();
    let subscriber = tracing_subscriber::registry().with(
        tracing_subscriber::fmt::layer()
            .with_writer(move || sink.clone())
            .with_ansi(false),
    );
    tracing::subscriber::with_default(subscriber, f);
    let bytes = buf.0.lock().unwrap().clone();
    String::from_utf8(bytes).unwrap()
}

#[test]
fn a_dropped_key_url_is_warned_and_a_kept_one_is_not() {
    let url = |u: &str| KeyParams {
        key_url: Some(u.into()),
        ..Default::default()
    };
    let out = logged(|| warn_dropped_url(&url("http://keys.example.test/k")));
    assert!(out.contains("key_url dropped"), "{out}");
    assert!(
        !out.contains("keys.example.test"),
        "the URL is never logged: {out}"
    );
    let out = logged(|| warn_dropped_url(&url("https://keys.example.test/k")));
    assert!(!out.contains("key_url dropped"), "{out}");
}

#[test]
fn the_resolved_key_status_is_logged_as_counts() {
    let out = logged(|| log_status(&KeyRing::none(), "disc"));
    assert!(out.contains("keys: resolved up front"), "{out}");
    assert!(
        out.contains("scope=disc") || out.contains("scope=\"disc\""),
        "{out}"
    );
}

// A disc-shaped folder (AACS/ and BDMV/STREAM/) holding a loose clip.
fn loose_folder(root: &std::path::Path) -> std::path::PathBuf {
    std::fs::create_dir_all(root.join("AACS")).unwrap();
    std::fs::create_dir_all(root.join("BDMV/STREAM")).unwrap();
    let clip = root.join("BDMV/STREAM/00001.m2ts");
    std::fs::write(&clip, b"").unwrap();
    clip
}

#[test]
fn a_disc_folder_missing_its_playlists_looks_up_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let clip = loose_folder(&dir.path().join("disc"));
    let f = factory(&[(Answer::Keydb, &[K1])], &Calls::default());
    let (set, _) = resolve_loose_clip(&clip, &f, None);
    assert!(matches!(set, Ok(None)), "{set:?}");
}

/// A URL pasted with stray characters is still the fallback after the keydb: the static
/// check reads it as the source does, without them.
#[test]
fn a_pasted_key_url_stays_the_fallback() {
    for url in [
        "https://keys.example.test/k\n",
        " https://keys.example.test/k\r\n",
        "\u{feff}https://keys.example.test/k\u{200b}",
    ] {
        let p = KeyParams {
            keydb_path: Some("keydb.cfg".into()),
            key_url: Some(url.into()),
            key_auth: Some("tok\n".into()),
            online_only: false,
        };
        assert!(key_url_rejection(&p).is_none(), "{url:?}");
        let labels: Vec<&str> = key_source_factory(&p)().iter().map(|s| s.label()).collect();
        assert_eq!(labels, ["keydb", "online"], "{url:?}");
    }
}

// A source that answered with a wrong key is followed by the one whose key opened the disc.
#[test]
fn won_source_is_the_last_source_that_returned_keys() {
    use libfreemkv::aacs::trace::{KeyNode, KeyOutcome, KeyStep, ResolutionTrace};

    let step = |who: &str| KeyStep {
        who: who.to_string(),
        path: vec![KeyNode::FoundUnitKeys],
        outcome: KeyOutcome::Resolved,
        matched_entry: None,
        store_entries: None,
    };
    let trace = ResolutionTrace {
        unlock: Vec::new(),
        keys: vec![step("keydb"), step("online")],
    };
    assert_eq!(won_source(&trace), Some("online".to_string()));
}

// Only the titles that play the clip are keyed: another title's missing key does not refuse
// it, and a clip whose own title has no key is refused.
#[test]
fn a_loose_clip_is_keyed_by_the_titles_that_play_it() {
    let dir = tempfile::tempdir().unwrap();
    let first = bd_image(&[Some(K1), Some(K2)], 2).write_folder(&dir.path().join("enc"));
    let second = first.with_file_name("00001.m2ts");
    let f = factory(&[(Answer::Keydb, &[K1])], &Calls::default());
    let (set, _) = resolve_loose_clip(&first, &f, None);
    assert!(set.as_ref().is_ok_and(Option::is_some), "{set:?}");
    let (set, _) = resolve_loose_clip(&second, &f, None);
    assert!(set.is_err(), "{set:?}");
}

// A symlinked clip is the clip it points to, not one named after the link.
#[cfg(unix)]
#[test]
fn a_symlinked_loose_clip_is_keyed_as_its_target() {
    let dir = tempfile::tempdir().unwrap();
    let target = bd_image(&[Some(K1), Some(K2)], 2).write_folder(&dir.path().join("enc"));
    let link = dir.path().join("movie.m2ts");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let f = factory(&[(Answer::Keydb, &[K1])], &Calls::default());
    let (set, _) = resolve_loose_clip(&link, &f, None);
    assert!(set.as_ref().is_ok_and(Option::is_some), "{set:?}");
}

// A disc folder the OS will not read is that error, not a clip with no key.
#[cfg(unix)]
#[test]
fn a_loose_clip_surfaces_a_read_error_from_its_disc_folder() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let clip = bd_image(&[Some(K1)], 1).write_folder(&dir.path().join("enc"));
    let locked = dir.path().join("enc/BDMV/PLAYLIST");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    // Root reads it anyway: nothing to test then.
    let readable = std::fs::read_dir(&locked).is_ok();
    let f = factory(&[(Answer::Keydb, &[K1])], &Calls::default());
    let (set, _) = resolve_loose_clip(&clip, &f, None);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        readable || matches!(set, Err(libfreemkv::Error::IoError { .. })),
        "{set:?}"
    );
}

#[test]
fn a_file_changed_under_the_scan_is_not_a_clip_with_no_key() {
    use libfreemkv::Error as E;
    let changed = E::DirImageFileChanged {
        path: "BDMV/index.bdmv".into(),
    };
    assert!(scan_error_surfaces(&changed));
    assert!(scan_error_surfaces(&E::Halted));
    let io = |kind| E::from(std::io::Error::from(kind));
    assert!(scan_error_surfaces(&io(
        std::io::ErrorKind::PermissionDenied
    )));
    assert!(!scan_error_surfaces(&io(std::io::ErrorKind::NotFound)));
    assert!(!scan_error_surfaces(&E::DirImageUnsupportedTree));
}

#[cfg(unix)]
#[test]
fn a_loose_clip_says_its_discs_key_file_cannot_be_read() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("disc");
    let clip = bd_image(&[Some(K1)], 1).write_folder(&root);
    let key_file = root.join("AACS/Unit_Key_RO.inf");
    let mode = std::fs::Permissions::from_mode;
    std::fs::set_permissions(&key_file, mode(0o000)).unwrap();
    // Root reads it anyway: nothing to test then.
    if std::fs::File::open(&key_file).is_ok() {
        return;
    }
    let f = factory(&[(Answer::Keydb, &[K1])], &Calls::default());
    let mut set = None;
    let log = logged(|| set = Some(resolve_loose_clip(&clip, &f, None).0));
    std::fs::set_permissions(&key_file, mode(0o644)).unwrap();
    assert!(matches!(set, Some(Ok(None))), "{set:?}");
    assert!(
        log.contains("loose clip: the disc's key file cannot be read"),
        "{log}"
    );
}
