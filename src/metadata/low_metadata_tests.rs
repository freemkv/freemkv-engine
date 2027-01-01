use super::*;
use std::cell::Cell;
use std::io::{Read, Write};
use std::sync::Mutex;

thread_local! {
    static RUNTIME_PROBES: Cell<usize> = const { Cell::new(0) };
}

pub(super) fn count_runtime_probe() {
    RUNTIME_PROBES.with(|count| count.set(count.get() + 1));
}

fn episodes(minutes: &[u16]) -> Vec<Episode> {
    minutes
        .iter()
        .enumerate()
        .map(|(i, &runtime_min)| Episode {
            number: (i + 1) as u16,
            name: String::new(),
            runtime_min,
        })
        .collect()
}

#[test]
fn low_align_tied_minimum_keeps_fallback() {
    assert_eq!(align_disc_offset(&[2400.0], &episodes(&[50, 40, 40]), 1), 1);
    assert_eq!(align_disc_offset(&[2400.0], &episodes(&[40, 50, 40]), 2), 2);
}

#[test]
fn low_align_non_finite_duration_adds_no_signal() {
    // Equal runtimes everywhere tie, so only a poisoned score could move off the fallback.
    for bad in [f64::NAN, f64::INFINITY] {
        assert_eq!(
            align_disc_offset(&[bad, 1800.0], &episodes(&[30; 6]), 3),
            3,
            "{bad}"
        );
    }
}

#[test]
fn low_align_oversized_count_is_checked_before_arithmetic() {
    for count in [65_536, 65_537] {
        let actual = std::panic::catch_unwind(|| {
            align_disc_offset(&vec![2400.0; count], &episodes(&[50, 40]), 1)
        });
        assert_eq!(
            actual.expect("oversized count must not panic"),
            1,
            "count {count}"
        );
    }
    assert_eq!(
        align_disc_offset(&vec![2400.0; 65_535], &episodes(&[50, 40]), 7),
        7
    );
}

#[test]
fn low_align_runtime_probes_are_bounded_after_indexing() {
    let mut eps = episodes(&vec![45; 512]);
    eps.last_mut().unwrap().runtime_min = 99;
    RUNTIME_PROBES.with(|count| count.set(0));
    assert_eq!(
        align_disc_offset(&[2700.0, 2700.0, 2700.0, 5940.0], &eps, 1),
        509
    );
    let probes = RUNTIME_PROBES.with(Cell::get);
    assert!(
        probes >= eps.len(),
        "runtime probe instrumentation is inactive: {probes}"
    );
    assert!(probes <= eps.len() + 4 * 509, "runtime probes: {probes}");
}

#[test]
fn low_align_preserves_unique_later_better_and_signal_guards() {
    assert_eq!(align_disc_offset(&[2400.0], &episodes(&[50, 40, 60]), 1), 2);
    assert_eq!(
        align_disc_offset(&[2400.0], &episodes(&[45, 45, 40, 60]), 4),
        3
    );
    assert_eq!(align_disc_offset(&[2400.0], &episodes(&[41, 40]), 1), 2);
    assert_eq!(align_disc_offset(&[2430.0], &episodes(&[41, 40]), 1), 1);
    assert_eq!(align_disc_offset(&[0.0], &episodes(&[50, 40]), 7), 7);
    assert_eq!(align_disc_offset(&[2400.0], &episodes(&[0, 0]), 7), 7);
    assert_eq!(align_disc_offset(&[], &episodes(&[40]), 7), 7);
    assert_eq!(align_disc_offset(&[2400.0], &[], 7), 7);
}

#[test]
fn low_align_preserves_first_duplicates_in_unsorted_episodes() {
    let mut eps = episodes(&[50, 40, 60]);
    eps.swap(0, 2);
    eps.push(Episode {
        number: 2,
        name: String::new(),
        runtime_min: 60,
    });
    assert_eq!(align_disc_offset(&[2400.0], &eps, 1), 2);
    let mut unknown = episodes(&[50, 0, 40]);
    unknown.push(Episode {
        number: 2,
        name: String::new(),
        runtime_min: 40,
    });
    assert_eq!(align_disc_offset(&[2400.0], &unknown, 1), 3);
}

#[test]
fn low_lookup_malformed_results_is_response_failure() {
    for response in [
        serde_json::json!({}),
        serde_json::json!({"results": null}),
        serde_json::json!({"results": {}}),
    ] {
        assert!(
            matches!(
                lookup_using("HEAT_UE", |_| Ok(response.clone())),
                Err(LookupFailed(None))
            ),
            "response: {response}"
        );
    }
    assert!(matches!(
        lookup_using("HEAT_UE", |_| Ok(serde_json::json!({"results": []}))),
        Ok(None)
    ));
}

#[test]
fn low_lookup_malformed_results_retains_guess_and_later_confident_match() {
    let guess = || serde_json::json!({"results": [{"media_type": "movie", "title": "Heat", "release_date": "", "id": 1}]});
    let found = lookup_using("HEAT_UE", |query| {
        if query == "Heat Ue" {
            Ok(guess())
        } else {
            Ok(serde_json::json!({}))
        }
    });
    assert!(matches!(&found, Err(LookupFailed(Some(candidate))) if candidate.tmdb_id == 1));
    assert_eq!(best_effort(found).unwrap().tmdb_id, 1);
    let found = lookup_using("HEAT_UE", |query| {
        if query == "Heat Ue" {
            Ok(serde_json::json!({"results": null}))
        } else {
            Ok(
                serde_json::json!({"results": [{"media_type": "movie", "title": "Heat", "release_date": "1995-01-01", "id": 2}]}),
            )
        }
    });
    assert_eq!(found.unwrap().unwrap().tmdb_id, 2);
}

#[derive(Default)]
struct RecordingSink(Mutex<Vec<String>>);
impl crate::Sink for RecordingSink {
    fn log(&self, level: crate::Level, message: &str) {
        assert!(matches!(level, crate::Level::Warn));
        self.0.lock().unwrap().push(message.to_owned());
    }
}

// Serve one canned `response` on loopback and point the TMDB base at it for this thread.
// Returns the server handle; joining it proves exactly one request arrived.
fn serve_once(response: Vec<u8>) -> std::thread::JoinHandle<()> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    super::TEST_API_BASE.with(|b| *b.borrow_mut() = Some(format!("http://{addr}")));
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0; 2048];
        let count = stream.read(&mut request).unwrap();
        let request = String::from_utf8_lossy(&request[..count]);
        assert_eq!(request.matches("GET ").count(), 1);
        stream.write_all(&response).unwrap();
    })
}

// Run each Client method against its own one-shot server answering `response`.
// All three must come back empty/failed, forwarding their failure to the sink.
fn assert_client_calls_fail(response: &[u8], expected: &str) {
    type Call = fn(&Client) -> bool;
    let calls: [(&str, Call); 3] = [
        ("search", |c| c.search("Heat", 5).is_empty()),
        ("lookup", |c| c.lookup("Heat").is_err()),
        ("season_episodes", |c| c.season_episodes(7, 3).is_empty()),
    ];
    for (name, call) in calls {
        let sink = RecordingSink::default();
        let server = serve_once(response.to_vec());
        assert!(call(&Client::new("SECRETKEY123", &sink)), "{name}");
        server.join().unwrap();
        assert_safe_warning(&sink, expected);
    }
}

fn assert_safe_warning(sink: &RecordingSink, expected: &str) {
    let logs = sink.0.lock().unwrap();
    assert_eq!(logs.len(), 1, "warnings: {logs:?}");
    assert!(logs[0].contains(expected), "warnings: {logs:?}");
    for forbidden in ["SECRETKEY123", "http://", "api_key=", "RAW_BODY_SECRET"] {
        assert!(!logs[0].contains(forbidden), "leaked {forbidden}: {logs:?}");
    }
}

#[test]
fn low_sink_reports_search_and_season_http_failures() {
    assert_client_calls_fail(
        b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        "503",
    );
}

#[test]
fn low_sink_reports_search_and_season_json_and_body_failures() {
    for response in [
        &b"HTTP/1.1 200 OK\r\nContent-Length: 15\r\nConnection: close\r\n\r\nRAW_BODY_SECRET"[..],
        &b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{"[..],
    ] {
        assert_client_calls_fail(response, "response");
    }
}

#[test]
fn low_sink_reports_search_and_season_transport_failures() {
    super::TEST_API_BASE.with(|b| *b.borrow_mut() = Some("api_key".to_string()));
    for context in ["search", "lookup", "season_episodes"] {
        let sink = RecordingSink::default();
        let client = Client::new("SECRETKEY123", &sink);
        match context {
            "search" => assert!(client.search("Heat", 5).is_empty()),
            "lookup" => assert!(client.lookup("Heat").is_err()),
            _ => assert!(client.season_episodes(7, 3).is_empty()),
        }
        assert_safe_warning(&sink, "transport");
    }
}

#[test]
fn low_sink_keeps_no_key_quiet_and_401_throttled() {
    let sink = RecordingSink::default();
    let client = Client::new("", &sink);
    assert!(client.lookup("Heat").unwrap().is_none());
    assert!(client.search("Heat", 5).is_empty());
    assert!(client.season_episodes(7, 3).is_empty());
    assert!(sink.0.lock().unwrap().is_empty());
    let client = Client::new("SECRETKEY123", &sink);
    for _ in 0..2 {
        let server = serve_once(
            b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
        );
        assert!(client.search("Heat", 5).is_empty());
        server.join().unwrap();
    }
    // The throttle is per client: its first 401 warns, the second does not.
    let logs = sink.0.lock().unwrap();
    assert_eq!(logs.len(), 1, "one 401 warning, no generic one: {logs:?}");
    assert_eq!(logs[0], "TMDB API key rejected (HTTP 401)");
}

// Serve `responses` in order (the last repeats) until `done` is set; returns the
// accepted-request counter. Lets a test count how many requests a lookup sent.
fn serve_counting(
    responses: Vec<Vec<u8>>,
) -> (
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    std::thread::JoinHandle<()>,
) {
    use std::sync::atomic::Ordering::SeqCst;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    super::TEST_API_BASE.with(|b| *b.borrow_mut() = Some(format!("http://{addr}")));
    let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (c, d) = (count.clone(), done.clone());
    let handle = std::thread::spawn(move || {
        while !d.load(SeqCst) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(std::time::Duration::from_millis(2));
                continue;
            };
            stream.set_nonblocking(false).unwrap();
            let n = c.fetch_add(1, SeqCst);
            let mut request = [0; 2048];
            let _ = stream.read(&mut request);
            let _ = stream.write_all(&responses[n.min(responses.len() - 1)]);
        }
    });
    (count, done, handle)
}

fn status_response(status: &str) -> Vec<u8> {
    format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes()
}

// Requests `Client::lookup("HEAT_UE")` (two query variants) sends for `responses`.
fn lookup_requests(responses: Vec<Vec<u8>>) -> (usize, Result<Option<TmdbResult>, LookupFailed>) {
    use std::sync::atomic::Ordering::SeqCst;
    let (count, done, server) = serve_counting(responses);
    let sink = RecordingSink::default();
    let found = Client::new("KEY", &sink).lookup("HEAT_UE");
    done.store(true, SeqCst);
    server.join().unwrap();
    (count.load(SeqCst), found)
}

#[test]
fn low_lookup_stops_on_errors_another_query_cannot_fix() {
    for status in [
        "401 Unauthorized",
        "429 Too Many Requests",
        "503 Unavailable",
    ] {
        let (requests, found) = lookup_requests(vec![status_response(status)]);
        assert_eq!(requests, 1, "{status}");
        assert!(matches!(found, Err(LookupFailed(None))), "{status}");
    }
}

#[test]
fn low_lookup_stops_on_transport_failure() {
    let calls = Cell::new(0);
    let found = lookup_using("HEAT_UE", |_| {
        calls.set(calls.get() + 1);
        Err(Failure::Stop)
    });
    assert_eq!(calls.get(), 1);
    assert!(matches!(found, Err(LookupFailed(None))));
    let sink = RecordingSink::default();
    super::TEST_API_BASE.with(|b| *b.borrow_mut() = Some("api_key".to_string()));
    assert!(matches!(
        fetch_multi("Heat", &Client::new("KEY", &sink)),
        Err(Failure::Stop)
    ));
}

#[test]
fn low_lookup_continues_past_a_query_specific_status() {
    let hit = br#"{"results":[{"media_type":"movie","title":"Heat","release_date":"1995-12-15","id":9}]}"#;
    let mut ok = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        hit.len()
    )
    .into_bytes();
    ok.extend_from_slice(hit);
    for status in [
        "422 Unprocessable Entity",
        "404 Not Found",
        "400 Bad Request",
    ] {
        let (requests, found) = lookup_requests(vec![status_response(status), ok.clone()]);
        assert_eq!(requests, 2, "{status}");
        assert_eq!(found.unwrap().unwrap().tmdb_id, 9, "{status}");
    }
}

fn ok_json(body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

#[test]
fn the_free_functions_return_what_tmdb_answers() {
    let hit = r#"{"results":[{"media_type":"movie","title":"Heat","release_date":"1995-12-15","id":2,"popularity":1.0}]}"#;
    let server = serve_once(ok_json(hit));
    let found = super::lookup("Heat", "KEY").unwrap().unwrap();
    server.join().unwrap();
    assert_eq!((found.title.as_str(), found.year), ("Heat", 1995));

    let server = serve_once(ok_json(hit));
    let found = super::search("Heat", "KEY", 5);
    server.join().unwrap();
    assert_eq!(found.len(), 1);

    let season = r#"{"episodes":[{"episode_number":1,"name":"Pilot","runtime":45}]}"#;
    let server = serve_once(ok_json(season));
    let eps = super::season_episodes(7, 1, "KEY");
    server.join().unwrap();
    assert_eq!(eps.len(), 1);
    assert_eq!(eps[0].name, "Pilot");
}

fn ok_response(body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

// Every failure keeps its cause for the front end, and an answered call has none.
#[test]
fn the_client_says_why_tmdb_did_not_answer() {
    let sink = RecordingSink::default();
    let client = Client::new("KEY", &sink);
    for (status, why) in [
        ("401 Unauthorized", Problem::BadKey),
        ("429 Too Many Requests", Problem::Busy),
        ("503 Unavailable", Problem::Http(503)),
    ] {
        let server = serve_once(status_response(status));
        assert!(client.search("Heat", 5).is_empty());
        server.join().unwrap();
        assert_eq!(client.problem(), Some(why), "{status}");
        let server = serve_once(status_response(status));
        assert_eq!(client.check_key(), Err(why), "{status}");
        server.join().unwrap();
    }
    for body in ["RAW", "{}"] {
        let server = serve_once(ok_response(body));
        assert!(client.search("Heat", 5).is_empty());
        server.join().unwrap();
        assert_eq!(client.problem(), Some(Problem::Unreadable), "{body}");
    }
    let server = serve_once(ok_response(r#"{"results":[]}"#));
    assert!(client.search("Heat", 5).is_empty());
    server.join().unwrap();
    assert_eq!(client.problem(), None, "no match is not a failure");
    let server = serve_once(ok_response(r#"{"images":{}}"#));
    assert_eq!(client.check_key(), Ok(()));
    server.join().unwrap();
    super::TEST_API_BASE.with(|b| *b.borrow_mut() = Some("api_key".to_string()));
    assert_eq!(client.check_key(), Err(Problem::Offline));
}

#[test]
fn posters_come_only_from_tmdbs_image_host_at_thumbnail_size() {
    assert_eq!(
        thumbnail_url("https://image.tmdb.org/t/p/w300/abc.jpg").as_deref(),
        Some("https://image.tmdb.org/t/p/w154/abc.jpg")
    );
    for other in [
        "",
        "https://image.tmdb.org/t/p/w300/",
        "https://image.tmdb.org/t/p/w300",
        "https://image.tmdb.org.example/t/p/w300/abc.jpg",
        "http://image.tmdb.org/t/p/w300/abc.jpg",
        "/abc.jpg",
    ] {
        assert_eq!(thumbnail_url(other), None, "{other}");
    }
    assert!(is_image(&[0xFF, 0xD8, 0xFF, 0xE0]) && is_image(b"\x89PNG\r\n\x1a\n...."));
    assert!(!is_image(b"<html>") && !is_image(b"GIF89a") && !is_image(b""));
}

// A reply that is JSON but not TMDB's (a captive portal, a proxy) is a failure with a cause
// for every call, and never proof that the key works.
#[test]
fn a_reply_of_the_wrong_shape_is_unreadable_for_every_call() {
    type Call = fn(&Client) -> bool;
    let calls: [(&str, &str, Call); 4] = [
        ("search", "results", |c| c.search("Heat", 5).is_empty()),
        ("lookup", "results", |c| c.lookup("Heat").is_err()),
        ("season", "episodes", |c| c.season_episodes(7, 3).is_empty()),
        ("check_key", "images", |c| {
            c.check_key() == Err(Problem::Unreadable)
        }),
    ];
    for (name, field, call) in calls {
        for body in [
            r#"{"error":"login required"}"#.to_string(),
            format!(r#"{{"{field}":null}}"#),
            "[]".to_string(),
        ] {
            let client = Client::new("KEY", &crate::NoopSink);
            let server = serve_once(ok_response(&body));
            assert!(call(&client), "{name}: {body}");
            server.join().unwrap();
            assert_eq!(
                client.problem(),
                Some(Problem::Unreadable),
                "{name}: {body}"
            );
        }
    }
}

// The season exists and TMDB answered: an empty list is not a failure.
#[test]
fn an_empty_season_is_an_answer() {
    let client = Client::new("KEY", &crate::NoopSink);
    let server = serve_once(ok_response(r#"{"episodes":[]}"#));
    assert!(client.season_episodes(7, 3).is_empty());
    server.join().unwrap();
    assert_eq!(client.problem(), None);
}

// A connection lost inside the body is the network's failure like one lost before the
// headers: Offline, and no peeled query is tried after it.
#[test]
fn a_connection_lost_in_the_body_is_offline_and_stops_the_lookup() {
    use std::sync::atomic::Ordering::SeqCst;
    let cut = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{".to_vec();
    let (count, done, server) = serve_counting(vec![cut]);
    let client = Client::new("KEY", &crate::NoopSink);
    let found = client.lookup("HEAT_UE");
    done.store(true, SeqCst);
    server.join().unwrap();
    assert!(matches!(found, Err(LookupFailed(None))));
    assert_eq!(client.problem(), Some(Problem::Offline));
    assert_eq!(count.load(SeqCst), 1);
}

// `poster` asks TMDB's image host only: a result naming another address is not fetched.
#[test]
fn a_poster_on_another_host_is_never_fetched() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let result = TmdbResult {
        title: "Heat".into(),
        year: 1995,
        poster_url: format!("http://{}/t/p/w300/a.jpg", listener.local_addr().unwrap()),
        overview: String::new(),
        media_type: MediaKind::Movie,
        tmdb_id: 1,
    };
    assert_eq!(poster(&result), None);
    let asked = listener.accept().map(|_| ());
    assert_eq!(asked.unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
}

// What a failed body read says: the reply's own content is unreadable (another query may do
// better), anything under it is the connection's failure.
#[test]
fn a_failed_body_read_is_the_connections_fault_unless_its_content_is() {
    use std::io::{Error, ErrorKind};
    let gzip = |kind: ErrorKind| Error::other(ureq::Error::Decompress("gzip", kind.into()));
    for e in [
        read_capped_bytes(&b"xx"[..], 1).unwrap_err(),
        Error::new(
            ErrorKind::InvalidData,
            serde_json::from_slice::<serde_json::Value>(b"{").unwrap_err(),
        ),
        gzip(ErrorKind::InvalidInput),
    ] {
        assert!(is_unreadable(&e), "{e:?}");
    }
    for e in [
        Error::from(ErrorKind::ConnectionReset),
        Error::new(ErrorKind::UnexpectedEof, "Peer disconnected"),
        Error::from_raw_os_error(5),
        Error::other(ureq::Error::ConnectionFailed),
        gzip(ErrorKind::UnexpectedEof),
    ] {
        assert!(!is_unreadable(&e), "{e:?}");
    }
}

// The fetch behind `poster`: a JPEG comes back whole; another type, an error status and a body
// over the cap give nothing.
#[test]
fn a_fetched_poster_is_an_image_within_the_cap() {
    let fetch = |status: &str, body: &[u8]| {
        let mut response = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        response.extend_from_slice(body);
        let (_, done, server) = serve_counting(vec![response]);
        let got = fetch_poster(&format!("{}/a.jpg", api_base()));
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        server.join().unwrap();
        got
    };
    let jpeg = |len: u64| {
        let mut body = vec![0u8; len as usize];
        body[..3].copy_from_slice(&[0xFF, 0xD8, 0xFF]);
        body
    };
    assert_eq!(fetch("200 OK", &jpeg(64)), Some(jpeg(64)));
    assert!(fetch("200 OK", &jpeg(MAX_POSTER_BYTES)).is_some());
    assert!(fetch("200 OK", &jpeg(MAX_POSTER_BYTES + 1)).is_none());
    assert!(fetch("200 OK", b"<html>login</html>").is_none());
    assert!(fetch("404 Not Found", &jpeg(64)).is_none());
}

#[test]
fn one_clients_rejected_key_does_not_silence_another() {
    let first = serve_once(status_response("401 Unauthorized"));
    let quiet = Client::new("SECRETKEY123", &crate::NoopSink);
    assert!(quiet.search("Heat", 5).is_empty());
    first.join().unwrap();
    let sink = RecordingSink::default();
    let second = serve_once(status_response("401 Unauthorized"));
    assert!(
        Client::new("SECRETKEY123", &sink)
            .search("Heat", 5)
            .is_empty()
    );
    second.join().unwrap();
    let logs = sink.0.lock().unwrap();
    assert_eq!(*logs, ["TMDB API key rejected (HTTP 401)"]);
}

#[test]
fn low_sink_reports_a_reply_of_the_wrong_shape() {
    assert_client_calls_fail(
        &ok_response(r#"{"error":"login required"}"#),
        "not a TMDB answer",
    );
}
