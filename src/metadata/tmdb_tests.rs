use super::*;
use crate::NoopSink;
use serde_json::{Value, json};
use std::io::{ErrorKind, Write as _};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

/// A film of a `search/multi` reply.
fn film(title: &str, date: &str, popularity: f64) -> Value {
    json!({"media_type": "movie", "title": title, "release_date": date, "popularity": popularity})
}

/// A show of a `search/multi` reply.
fn series(name: &str, date: &str, popularity: f64) -> Value {
    json!({"media_type": "tv", "name": name, "first_air_date": date, "popularity": popularity})
}

fn hits(items: &[Value]) -> Fetched {
    Ok(json!({"results": items}))
}

// What a query the test does not name gets.
fn nothing() -> Fetched {
    hits(&[])
}
fn stops() -> Fetched {
    Err(Failure::Stop)
}

/// The lookup of `label` when TMDB finds one item for each of these queries, and `other` for any
/// query but these.
fn look_up(
    label: &str,
    answers: &[(&str, Value)],
    other: fn() -> Fetched,
) -> Result<Option<TmdbResult>, LookupFailed> {
    lookup_using(label, |q| {
        let answer = answers.iter().find(|(query, _)| *query == q);
        answer.map_or_else(other, |(_, item)| hits(std::slice::from_ref(item)))
    })
}

/// The title [`look_up`] settles on.
fn title_found(label: &str, answers: &[(&str, Value)], other: fn() -> Fetched) -> String {
    look_up(label, answers, other).unwrap().unwrap().title
}

/// The label, and the title and year a match is asked for.
type Match<'a> = (&'a str, &'a str, u16);

#[track_caller]
fn confident(cases: &[Match<'_>]) {
    for &(label, title, year) in cases {
        assert!(is_confident_match(label, title, year), "{label}: {title}");
    }
}

#[track_caller]
fn not_confident(cases: &[Match<'_>]) {
    for &(label, title, year) in cases {
        assert!(!is_confident_match(label, title, year), "{label}: {title}");
    }
}

#[track_caller]
fn cleans(cases: &[(&str, &str)]) {
    for &(label, want) in cases {
        assert_eq!(clean_title(label), want, "{label}");
    }
}

#[track_caller]
fn queries(label: &str, want: &[&str]) {
    assert_eq!(query_variants(label), want, "{label}");
}

fn is_asked(label: &str, title: &str) -> bool {
    query_variants(label).iter().any(|v| v == title)
}

// ── The title in a label ──

#[test]
fn clean_title_title_cases_a_label() {
    cleans(&[
        ("AURORA_DRIFT_TWO", "Aurora Drift Two"),
        ("K_FOR_KESTREL", "K For Kestrel"),
        ("STAR-RANGER", "Star Ranger"),
        ("", ""),
    ]);
}

#[test]
fn clean_title_strips_trailing_format_words() {
    cleans(&[
        ("AURORA_DRIFT_TWO_4K_UHD", "Aurora Drift Two"),
        ("AURORA_DRIFT_TWO_4K_ULTRA_HD", "Aurora Drift Two"),
        ("THE_MATRIX_BLU_RAY", "The Matrix"),
        ("THE_MATRIX_BLURAY", "The Matrix"),
        ("THE_MATRIX_DVD", "The Matrix"),
        // A chained tail peels off group by group.
        ("MOVIE_4K_UHD_BLURAY", "Movie"),
        ("THE_MATRIX_4K_UHD_BLURAY", "The Matrix"),
    ]);
}

// Retail labels carry a trademark glyph or punctuation after the format word.
#[test]
fn clean_title_strips_suffix_followed_by_trademark_or_punctuation() {
    cleans(&[
        ("Fight Club - Ultra HD™", "Fight Club"),
        ("Wraithline 4K Ultra HD®", "Wraithline"),
        ("The Matrix Blu-ray.", "The Matrix"),
    ]);
}

// A format word that is NOT at the end must not truncate the title.
#[test]
fn clean_title_keeps_embedded_format_words() {
    let about = "Documentary About Dvd Collections";
    cleans(&[
        ("DOCUMENTARY_ABOUT_DVD_COLLECTIONS", about),
        ("DOCUMENTARY_ABOUT_DVD_COLLECTIONS™", about),
        ("HOLIDAY_BLURAY_SPECIAL", "Holiday Bluray Special"),
    ]);
}

// Left in the query, the year of a retail title ("Drive (2011)") makes TMDB find nothing. A bare
// year is part of the title.
#[test]
fn clean_title_strips_only_a_parenthesized_year() {
    cleans(&[
        ("Drive (2011) - 4K Ultra HD", "Drive"),
        ("Zombieland (2009)", "Zombieland"),
        ("The Matrix (1999) BLURAY", "The Matrix"),
        ("BLADE_RUNNER_2049", "Blade Runner 2049"),
        ("1917", "1917"),
    ]);
}

#[test]
fn strip_paren_year_boundaries() {
    for (label, want) in [
        ("Drive (2011)", "Drive "),
        ("(2011)", ""),
        ("(2001) x (2002)", " x "),
        ("Amélie (2001)", "Amélie "),
        ("Se7en (1995)", "Se7en "),
    ] {
        assert_eq!(strip_paren_year(label).0, want, "{label}");
    }
    // Not four digits, or not in a pair of parentheses.
    for kept in [
        "(201)", "(20111)", "(20)", "(abcd)", "(20a1)", "(2011", "2011)",
    ] {
        assert_eq!(strip_paren_year(kept).0, kept);
    }
}

// 'İ' and 'ẞ' change their byte length in lower case: an offset found in the lowercased label is
// no char boundary of the label itself.
#[test]
fn clean_title_multibyte_lowercase_does_not_panic() {
    for label in ["İẞẞdvd", "İstanbul DVD", "Straße ẞ Blu-ray"] {
        let _ = clean_title(label);
    }
    assert!(!clean_title("İẞẞ 4K UHD").is_empty());
}

#[test]
fn clean_title_strips_trailing_tv_season_and_disc_markers() {
    cleans(&[
        ("LORD_OF_THE_RINGS_DISC_1", "Lord Of The Rings"),
        ("LONGACRE_SEASON_5_DISC_2", "Longacre"),
        ("VICTORIA SERIES 2 DISC 2", "Victoria"),
        ("Turn - Staffel 3 - Disc 2", "Turn"),
        ("Les Revenants Saison 1", "Les Revenants"),
        ("Show Season 99", "Show"),
    ]);
}

// "Vol.", "Volume" and "Part" belong to film titles, and so does "Season" without a number.
#[test]
fn clean_title_keeps_volume_part_and_a_bare_season_word() {
    cleans(&[
        ("KILL_BILL_VOL_2", "Kill Bill Vol 2"),
        (
            "GUARDIANS_OF_THE_GALAXY_VOL_2",
            "Guardians Of The Galaxy Vol 2",
        ),
        ("WRAITHLINE_PART_TWO", "Wraithline Part Two"),
        ("SILLY_SEASON", "Silly Season"),
        ("OPEN_SEASON", "Open Season"),
    ]);
}

#[test]
fn clean_title_strips_any_disc_number_disc_from_label_accepts() {
    cleans(&[
        ("THE_OFFICE_SEASON_3_DISC_5", "The Office"),
        ("THE_OFFICE_DISK_12", "The Office"),
        ("Heat Disc 99", "Heat"),
        ("Heat Disc 100", "Heat Disc 100"),
    ]);
    assert!(is_asked("THE_OFFICE_SEASON_3_DISC_5", "The Office"));
}

#[test]
fn a_season_number_out_of_range_stays_in_the_title() {
    cleans(&[("F1_SEASON_2021", "F1 Season 2021")]);
    queries("F1_SEASON_2021", &["F1 Season 2021"]);
    not_confident(&[("F1_SEASON_2021", "F1", 2025)]);
}

#[test]
fn strip_trailing_season_needs_a_marker_word_of_its_own_and_a_number() {
    for (label, want) in [
        ("endeavour season 5", Some("endeavour")),
        ("victoria series 2", Some("victoria")),
        ("off season 2", Some("off")),
        ("season 2", Some("")),
        ("open season", None),
        ("kill bill vol 2", None),
        ("blade runner 2049", None),
        ("offseason 2", None),
        ("postseason 3", None),
    ] {
        assert_eq!(strip_trailing_season(label), want, "{label}");
    }
}

// Accented titles must be able to match, and a run of separators is one space.
#[test]
fn norm_keeps_accents_and_collapses_separators() {
    for (title, want) in [
        ("Amélie", "amélie"),
        ("amélie", "amélie"),
        ("Pokémon", "pokémon"),
        ("Top  Gun", "top gun"),
        ("Top Gun: Maverick", "top gun maverick"),
        ("Top___Gun", "top gun"),
        ("Jaws 3-D", "jaws 3d"),
    ] {
        assert_eq!(norm(title), want, "{title}");
    }
}

// ── The season and disc numbers in a label ──

#[track_caller]
fn seasons(cases: &[(&str, Option<u16>)]) {
    for &(label, want) in cases {
        assert_eq!(season_from_label(label), want, "{label}");
    }
}

#[track_caller]
fn discs(cases: &[(&str, Option<u16>)]) {
    for &(label, want) in cases {
        assert_eq!(disc_from_label(label), want, "{label}");
    }
}

#[test]
fn season_and_disc_from_label() {
    seasons(&[
        ("ENDEAVOUR SEASON 5 DISC 2", Some(5)),
        ("VICTORIA SERIES 2 DISC 2", Some(2)),
        ("GAMEOFTHRONES_S3_DISC1", Some(3)),
        ("Turn - Staffel 3 - Disc 2", Some(3)),
        ("KUNG_FU_SEASON1_D3", Some(1)),
        ("THE MATRIX", None),
    ]);
    discs(&[
        ("ENDEAVOUR SEASON 5 DISC 2", Some(2)),
        ("GOT_S3_D4", Some(4)),
        ("BATMAN_BD1", Some(1)),
        ("KUNG_FU_SEASON1_D3", Some(3)),
        ("THE MATRIX", None),
    ]);
    confident(&[("KUNG_FU_SEASON1_D3", "Kung Fu", 1972)]);
}

#[test]
fn season_and_disc_numbers_are_one_to_ninety_nine() {
    seasons(&[
        ("Show Season 0", None),
        ("Show Season 99", Some(99)),
        ("Show Season 100", None),
        ("Show S2019", None),
        ("Show Season 05", Some(5)),
        ("Show Season 99999999", None),
    ]);
    discs(&[
        ("Show Disc 0", None),
        ("Show D100", None),
        ("Show D2", Some(2)),
    ]);
}

#[test]
fn a_compound_season_word_is_no_season_marker() {
    seasons(&[
        ("OFFSEASON_3", None),
        ("POSTSEASON_2", None),
        ("The Preseason 1", None),
        ("OFF_SEASON_3", Some(3)),
        ("SIMPSONSSEASON12DISC1", Some(12)),
    ]);
    discs(&[("SIMPSONSSEASON12DISC1", Some(1))]);
}

#[test]
fn a_capacity_code_is_no_disc_number() {
    discs(&[
        ("SHOW_S1_BD50", None),
        ("SHOW_S1_BD25", None),
        ("SHOW_S1_BD66", None),
        ("FARGO_S2BD50", None),
        ("SHOW_S1_BD50_D2", Some(2)),
        ("BD1", Some(1)),
        ("SHOW_S1_BD24", Some(24)),
        ("FARGO_S2BD3", Some(3)),
    ]);
    seasons(&[("SHOW_S1_BD50", Some(1)), ("FARGO_S2BD50", Some(2))]);
}

#[test]
fn a_joined_season_and_disc_token_names_both() {
    for (label, season, disc) in [
        ("FARGO_S2D3", 2, 3),
        ("S01D02", 1, 2),
        ("S2D1", 2, 1),
        ("STAR_TREK_S3D2", 3, 2),
        ("FARGO_S2DISC3", 2, 3),
        ("FARGO_SEASON2D3", 2, 3),
    ] {
        seasons(&[(label, Some(season))]);
        discs(&[(label, Some(disc))]);
    }
    for label in ["FARGO_S2D100", "FARGO_S0D1", "HEAT_S2D"] {
        seasons(&[(label, None)]);
        discs(&[(label, None)]);
    }
    let both = [
        film("Fargo", "1996-03-08", 90.0),
        series("Fargo", "2014-04-15", 10.0),
    ];
    let found = lookup_using("FARGO_S2D3", |q| match q {
        "Fargo" => hits(&both),
        _ => nothing(),
    });
    assert_eq!(found.unwrap().unwrap().media_type, MediaKind::Tv);
    let media = crate::metadata::MediaMetadata::resolve(&Default::default(), None, &["FARGO_S2D3"]);
    assert_eq!(
        (media.kind, media.season, media.disc),
        (Some(MediaKind::Tv), Some(2), Some(3))
    );
}

// ── The request ──

#[test]
fn urlencoded_keeps_allowed_chars_and_encodes_each_other_byte() {
    for (text, want) in [
        ("hello", "hello"),
        ("hello world", "hello+world"),
        ("name=value", "name%3Dvalue"),
        ("a-b_c.d", "a-b_c.d"),
        ("Amélie", "Am%C3%A9lie"),
        ("千", "%E5%8D%83"),
    ] {
        assert_eq!(urlencoded(text), want);
    }
}

// Neither a disc's label nor a malformed key can add a parameter or a fragment to the URL.
#[test]
fn search_url_encodes_both_key_and_query() {
    let url = search_multi_url("a&b=c #x", "key with space&evil=1");
    assert!(url.starts_with("https://api.themoviedb.org/3/search/multi?"));
    assert!(url.contains("api_key=key+with+space%26evil%3D1"), "{url}");
    assert!(url.contains("query=a%26b%3Dc+%23x"), "{url}");
    assert_eq!(url.matches('&').count(), 2, "&query= and &page=: {url}");
    assert!(!url.contains(['#', ' ']), "{url}");
}

// The URL carries the api_key: a followed redirect would hand it to whatever host it names.
#[test]
fn tmdb_agent_follows_no_redirects() {
    assert_eq!(AGENT.config().max_redirects(), 0);
}

#[test]
fn a_name_lookup_has_its_own_deadline() {
    let agent = build_agent(Duration::from_secs(10));
    let limits = agent.config().timeouts();
    assert_eq!(limits.resolve, Some(Duration::from_secs(30)));
}

// A URL `ureq` refuses is printed by the error's own Display, api_key and all; and the label,
// which is untrusted, reaches the log escaped.
#[test]
fn a_transport_failure_logs_no_api_key_and_no_control_character() {
    let client = Client::new("", &NoopSink);
    let out = crate::test_fixtures::logged(|| {
        let got = fetch_url_checked("api_key=SECRETKEY123", "a\u{1b}[31mb\nc", &client);
        assert!(got.is_err());
    });
    assert!(out.contains("tmdb: request failed"), "logged: {out}");
    assert!(!out.contains("SECRETKEY123"), "key leaked: {out}");
    assert!(out.contains(r"a\u{1b}[31mb\nc"), "logged: {out}");
    assert!(!out.contains('\u{1b}'), "raw escape: {out}");
}

// An unusable address turns any request into a recorded problem, with no network.
#[test]
fn search_empty_api_key_or_query_yields_empty() {
    TEST_API_BASE.with(|b| *b.borrow_mut() = Some("api_key".to_string()));
    for (key, query) in [("", "Some Movie"), ("key", ""), ("key", "   ")] {
        let client = Client::new(key, &NoopSink);
        assert!(client.search(query, 5).is_empty());
        assert_eq!(client.problem(), None, "{key:?} {query:?} was sent");
    }
    TEST_API_BASE.with(|b| *b.borrow_mut() = None);
}

// TMDB would answer each of these with an error: 401 without a key, 422 without a query.
#[test]
fn lookup_without_a_key_or_a_title_asks_nothing() {
    for (label, key) in [("Some Movie", ""), ("", "some_key"), ("   ", "some_key")] {
        assert!(lookup(label, key).unwrap().is_none(), "{label:?} {key:?}");
    }
}

// ── The reply ──

/// A server that hands its one connection to `reply`; its address, and its thread.
fn serve(reply: impl FnOnce(TcpStream) + Send + 'static) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || reply(listener.accept().unwrap().0));
    (url, server)
}

// However quick each read is, the body as a whole has its deadline.
#[test]
fn a_body_that_stalls_or_trickles_times_out() {
    type Body = fn(TcpStream);
    let stalls: Body = |_| std::thread::sleep(Duration::from_secs(4));
    let trickles: Body = |mut c| {
        for _ in 0..80 {
            std::thread::sleep(Duration::from_millis(50));
            if c.write_all(b" ").is_err() {
                break;
            }
        }
    };
    for (case, body) in [("stalls", stalls), ("trickles", trickles)] {
        let (url, server) = serve(move |mut c| {
            let _ = c.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 200\r\n\r\n{");
            body(c)
        });
        let agent = build_agent(Duration::from_millis(300));
        let started = Instant::now();
        let resp = agent.get(url).call().unwrap();
        assert!(read_capped_json(resp).is_err(), "{case}");
        assert!(started.elapsed() < Duration::from_secs(3), "{case}");
        server.join().unwrap();
    }
}

#[test]
fn read_capped_bytes_takes_a_body_of_the_cap_and_no_more() {
    let read = |len: usize, cap| read_capped_bytes(std::io::Cursor::new(vec![b'x'; len]), cap);
    assert_eq!(read(10, MAX_TMDB_BYTES).unwrap(), [b'x'; 10]);
    assert_eq!(read(100, 100).unwrap().len(), 100);
    assert_eq!(read(101, 100).unwrap_err().kind(), ErrorKind::InvalidData);
    assert_eq!(MAX_TMDB_BYTES, 2_097_152);
}

#[test]
fn read_capped_json_rejects_an_oversized_body_of_a_real_response() {
    let (url, server) = serve(|mut c| {
        let _ = std::io::Read::read(&mut c, &mut [0u8; 1024]); // the request
        let len = MAX_TMDB_BYTES + 1024;
        let header = format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nConnection: close");
        c.write_all(format!("{header}\r\n\r\n").as_bytes()).unwrap();
        c.write_all(&vec![b'{'; len as usize]).unwrap();
    });
    let resp = build_agent(Duration::from_secs(5)).get(url).call().unwrap();
    // The message, for a body cut off at the cap is invalid JSON of the same `ErrorKind`.
    let err = read_capped_json(resp).unwrap_err().to_string();
    assert_eq!(err, "tmdb response exceeded size cap");
    server.join().unwrap();
}

#[test]
fn parse_result_carries_poster_overview_id_and_the_right_date() {
    let movie = json!({"media_type": "movie", "title": "Heat", "id": 949,
        "release_date": "1995-12-15", "first_air_date": "2001-01-01",
        "poster_path": "/h.jpg", "overview": "A heist.", "popularity": 3.0});
    let (r, popularity) = parse_result(&movie).unwrap();
    assert_eq!((r.title.as_str(), r.year, r.tmdb_id), ("Heat", 1995, 949));
    assert_eq!(r.media_type, "movie");
    assert_eq!(r.overview, "A heist.");
    assert_eq!(r.poster_url, "https://image.tmdb.org/t/p/w300/h.jpg");
    assert_eq!(popularity, 3.0);
    let tv = json!({"media_type": "tv", "name": "Severance", "id": 95396,
        "release_date": "1999-01-01", "first_air_date": "2022-02-18"});
    let (r, _) = parse_result(&tv).unwrap();
    assert_eq!(
        (r.title.as_str(), r.year, r.tmdb_id),
        ("Severance", 2022, 95396)
    );
    assert_eq!(r.media_type, "tv");
    let slashless = json!({"media_type": "movie", "title": "X", "poster_path": "h.jpg"});
    assert_eq!(parse_result(&slashless).unwrap().0.poster_url, "");
    assert!(parse_result(&json!({"media_type": "movie", "title": ""})).is_none());
}

#[test]
fn old_tmdb_result_json_reads_media_type_leniently() {
    let base = r#"{"title":"T","year":2020,"poster_url":"","overview":"""#;
    for (extra, want) in [
        (r#","media_type":"tv"}"#, MediaKind::Tv),
        (r#","media_type":"movie"}"#, MediaKind::Movie),
        (r#","media_type":""}"#, MediaKind::Movie),
        (r#","media_type":"anime"}"#, MediaKind::Movie),
        ("}", MediaKind::Movie),
    ] {
        let r: TmdbResult = serde_json::from_str(&format!("{base}{extra}")).unwrap();
        assert_eq!(r.media_type, want, "{extra}");
    }
    let tv = result("T", 1, MediaKind::Tv, 0);
    assert_eq!(serde_json::to_value(&tv).unwrap()["media_type"], "tv");
}

#[test]
fn parse_episodes_reads_number_name_runtime() {
    let eps = parse_episodes(&json!({"episodes": [
        {"episode_number": 1, "name": "Muse", "runtime": 89},
        {"episode_number": 2, "name": "Cartouche", "runtime": 89},
        {"episode_number": 3, "name": "Passenger"}
    ]}));
    let eps: Vec<_> = eps
        .iter()
        .map(|e| (e.number, e.name.as_str(), e.runtime_min))
        .collect();
    assert_eq!(
        eps,
        [(1, "Muse", 89), (2, "Cartouche", 89), (3, "Passenger", 0)]
    );
    assert!(parse_episodes(&json!({})).is_empty());
}

#[test]
fn numbered_episode_names_ignores_tmdb_runtime_and_count() {
    let episodes = [Episode {
        number: 4,
        name: "Fourth".into(),
        runtime_min: 180,
    }];
    let got = numbered_episode_names(3, &episodes, 3);
    let got: Vec<_> = got.iter().map(|a| (a.episode, a.name.as_str())).collect();
    assert_eq!(got, [(3, ""), (4, "Fourth"), (5, "")]);
}

// ── The best of several results ──

fn pick(query: &str, items: &[Value], prefer_tv: bool) -> TmdbResult {
    pick_best(query, items, prefer_tv, &[]).unwrap()
}

// An exact title first, then one with a date (the library folder needs its year), then the most
// popular: whichever of the two TMDB lists first.
#[test]
fn pick_best_ranks_exact_then_dated_then_popular() {
    let collection = json!({"media_type": "collection", "name": "Wraithline Collection",
        "popularity": 190.0});
    let person = json!({"media_type": "person", "name": "Someone", "popularity": 80.0});
    for (case, query, other, best) in [
        (
            "a collection is no film",
            "",
            collection.clone(),
            film("Wraithline: Part Two", "2024-02-27", 120.0),
        ),
        (
            "a person is no film",
            "",
            person.clone(),
            film("Arrival", "2016-11-11", 40.0),
        ),
        (
            "a date beats popularity",
            "",
            film("Wraithline Part Two", "", 500.0),
            film("Wraithline: Part Two", "2024-02-27", 10.0),
        ),
        (
            "both dated: the more popular",
            "",
            film("Low", "2010-01-01", 5.0),
            film("High", "2011-01-01", 99.0),
        ),
        (
            "an exact title beats popularity",
            "Undertow",
            film("Captain Nova: Undertow", "2016-04-27", 200.0),
            film("Undertow", "2024-04-10", 30.0),
        ),
        (
            "exact whatever the punctuation and case",
            "Skyburner Ace",
            film("Skyburner", "1986-05-16", 90.0),
            film("Skyburner: Ace", "2022-05-24", 50.0),
        ),
        (
            "an undated title is not exact",
            "Heat",
            film("Heat", "", 10.0),
            film("Heat Wave", "2001-01-01", 1.0),
        ),
    ] {
        for items in [[&other, &best], [&best, &other]] {
            let r = pick(query, &items.map(Value::clone), false);
            assert_eq!(best["title"], r.title, "{case}");
            let date = best["release_date"].as_str().unwrap();
            assert!(date.starts_with(&r.year.to_string()), "{case}: {}", r.year);
        }
    }
    assert!(pick_best("", &[person, collection], false, &[]).is_none());
}

#[test]
fn pick_best_keeps_the_first_of_equally_popular_candidates() {
    let equal = ["First", "Second"].map(|title| film(title, "2001-01-01", 5.0));
    assert_eq!(pick("Q", &equal, false).title, "First");
}

#[test]
fn pick_best_ranks_an_exact_title_above_a_non_exact_even_when_the_year_differs() {
    let items = [
        film("Heat Wave", "1995-01-01", 99.0),
        film("Heat", "2001-01-01", 1.0),
    ];
    let best = pick_best("Heat", &items, false, &[1995]).unwrap();
    assert_eq!(best.title, "Heat");
}

// A season in the label makes it a show, among exact titles only: a stray marker on a film's disc
// cannot drag it to an undated or unrelated show.
#[test]
fn pick_best_prefers_tv_only_among_equally_good_titles() {
    let exact = [
        film("Longacre", "2003-01-01", 500.0),
        series("Longacre", "2012-01-08", 30.0),
    ];
    let show = pick("Longacre", &exact, true);
    assert_eq!((show.media_type, show.year), (MediaKind::Tv, 2012));
    assert_eq!(pick("Longacre", &exact, false).media_type, "movie");

    for (query, film, undated) in [
        (
            "Heat",
            film("Heat", "1995-12-15", 40.0),
            series("Heat", "", 90.0),
        ),
        (
            "Nightliner",
            film("Nightliner Rising", "2001-01-01", 1.0),
            series("Nightliner Falls", "", 90.0),
        ),
    ] {
        for items in [[film.clone(), undated.clone()], [undated, film]] {
            assert_eq!(pick(query, &items, true).media_type, "movie", "{query}");
        }
    }
}

// ── The list a user corrects a title from ──

fn ranked(query: &str, items: &[Value]) -> Vec<String> {
    let ranked = rank_search_results(query, items, 10);
    ranked.into_iter().map(|r| r.title).collect()
}

#[test]
fn rank_search_results_orders_exact_dated_first_then_dated_then_popularity() {
    let undertow = [
        film("Captain Nova: Undertow", "2016-04-27", 200.0),
        film("Undertow", "2024-04-10", 30.0),
        film("Some Undated Undertow Thing", "", 500.0),
    ];
    assert_eq!(
        ranked("Undertow", &undertow),
        [
            "Undertow",
            "Captain Nova: Undertow",
            "Some Undated Undertow Thing"
        ]
    );
    // An undated title is neither exact nor dated.
    let heat = [film("Heat", "", 90.0), film("Heat Wave", "2001-01-01", 1.0)];
    assert_eq!(ranked("Heat", &heat), ["Heat Wave", "Heat"]);
    let low = film("Low", "2001-01-01", 1.0);
    let high = film("High", "2002-01-01", 50.0);
    for items in [[low.clone(), high.clone()], [high, low]] {
        assert_eq!(ranked("Q", &items), ["High", "Low"]);
    }
}

#[test]
fn rank_search_results_respects_limit() {
    let three = ["A", "B", "C"].map(|title| film(title, "2001-01-01", 1.0));
    assert_eq!(rank_search_results("", &three, 2).len(), 2);
    assert!(rank_search_results("anything", &[], 5).is_empty());
}

fn result(title: &str, year: u16, kind: MediaKind, id: u64) -> TmdbResult {
    TmdbResult {
        title: title.into(),
        year,
        poster_url: format!("https://image.test/{id}.jpg"),
        overview: String::new(),
        media_type: kind,
        tmdb_id: id,
    }
}

fn exact_id(results: &[TmdbResult], name: &str, kind: MediaKind, year: u16) -> Option<u64> {
    exact_match(results, name, kind, year).map(|r| r.tmdb_id)
}

#[test]
fn exact_match_takes_the_one_title_of_that_kind() {
    let results = [
        result("Aurora Drift Two", 2016, MediaKind::Tv, 1),
        result("Aurora Drift Three", 2023, MediaKind::Tv, 2),
        result("Aurora Drift Two", 2016, MediaKind::Movie, 3),
    ];
    let hit = exact_id(&results, "aurora drift two", MediaKind::Tv, 0);
    assert_eq!(hit, Some(1));
}

#[test]
fn exact_match_refuses_remakes_and_near_names() {
    let results = [
        result("K For Kestrel", 1990, MediaKind::Movie, 1),
        result("K For Kestrel", 2017, MediaKind::Movie, 2),
        result("K For Kestrel II", 2019, MediaKind::Movie, 3),
    ];
    let of = |name, year| exact_id(&results, name, MediaKind::Movie, year);
    assert_eq!(of("K For Kestrel", 0), None);
    assert_eq!(of("K For Kestre", 0), None);
    assert_eq!(of("K For Kestrel", 2017), Some(2));
}

// ── The shorter titles asked when a label finds nothing ──

// "Batman v Superman: Dawn of Justice: UE" finds nothing until its last word is peeled. Numbers
// and roman numerals name a sequel: peeled, they would find the first film.
#[test]
fn trailing_junk_is_editions_regions_formats_and_codes_but_no_sequel_marker() {
    for junk in [
        "UE", "SE", "Ultimate", "Edition", "Cut", "UK", "NA", "BD", "UHD", "Region", "Usa",
        "Video", "Bluray", "Hd", "UPT1", "G51", "BD3", "3D", "4K", "D2",
    ] {
        assert!(is_trailing_junk(junk), "{junk}");
    }
    for keep in [
        "3", "2049", "II", "III", "IV", "X", "1917", "Heat", "Maverick", "ABCDEFG", "Alien",
    ] {
        assert!(!is_trailing_junk(keep), "{keep}");
    }
}

#[test]
fn query_variants_peel_an_edition_after_asking_the_whole_label() {
    let label = "Batman v Superman: Dawn of Justice: UE";
    let asked = query_variants(label);
    assert_eq!(asked[0], clean_title(label));
    let film = "Batman v Superman: Dawn of Justice";
    assert!(asked.iter().any(|q| norm(q) == norm(film)), "{asked:?}");
    // The match is judged by the same peeled titles, or every edition would go to review.
    confident(&[(label, film, 2016)]);
    not_confident(&[("Some Film UE", "Some Film", 0)]);
}

#[test]
fn query_variants_stop_at_a_sequel_number() {
    queries("ALIEN_3", &["Alien 3"]);
    queries("ROCKY_II", &["Rocky Ii"]);
    not_confident(&[("ALIEN_3", "Alien", 1979)]);
}

#[test]
fn query_variants_peel_trailing_codes_and_disc_suffixes() {
    for (label, title) in [
        ("SPRITELINGS_UPT1", "Spritelings"),
        ("NIGHTLINER_3D", "Nightliner"),
        ("SHOW_S1_DISC_2", "Show"),
        ("SHOW_S1_DISC2", "Show"),
    ] {
        assert!(is_asked(label, title), "{:?}", query_variants(label));
    }
}

#[test]
fn query_variants_of_nothing_are_empty() {
    for label in ["", "___", "SEASON_2", "DISC1"] {
        queries(label, &[]);
    }
}

#[test]
fn a_sequel_number_run_on_is_never_peeled() {
    let guardians = "Guardians of the Galaxy";
    not_confident(&[
        ("DUNE_PART2", "Dune", 2021),
        ("Dune Part2", "Dune", 2021),
        ("DUNE_PART2_UHD_BD3", "Dune", 2021),
        ("GUARDIANS_OF_THE_GALAXY_VOL2", guardians, 2014),
        ("GUARDIANS_OF_THE_GALAXY_VOL.2", guardians, 2014),
        ("IT_CHAPTER2", "It", 2017),
        ("TOY_STORY3", "Toy", 2001),
        ("SPIDER_MAN3", "Spider", 2002),
        ("F1_SEASON2021", "F1", 2025),
        ("AMERICAN_PIE2", "American", 1999),
        ("MAD_MAX2", "Mad", 2000),
        ("ICE_AGE2", "Ice", 2000),
        ("DEEP_BLUE_SEA2", "Deep Blue", 2003),
        ("IT_CH2", "It", 2017),
        ("STAR_WARS_EP5", "Star Wars", 1977),
        ("DUNE_PART2DISC1", "Dune", 2021),
    ]);
    let vol2 = "Guardians of the Galaxy Vol. 2";
    confident(&[
        ("GUARDIANS_OF_THE_GALAXY_VOL2", vol2, 2017),
        ("TOY_STORY3", "Toy Story 3", 2010),
    ]);
}

#[test]
fn packaging_codes_are_still_peeled() {
    for suffix in [
        "BD3", "UPT1", "UPB1", "G51", "D2", "3D", "4K", "BDROM1", "DVD5", "DVD9", "DVDROM1",
        "CDROM1", "DISCO1", "DISQUE1", "4KUHD", "3DBD", "1080P", "10BIT", "2DISC", "1OF2",
    ] {
        confident(&[(&format!("HEAT_{suffix}"), "Heat", 1995)]);
    }
    confident(&[
        ("HEAT_50TH_ANNIVERSARY_EDITION", "Heat", 1995),
        ("HEAT_2ND_EDITION", "Heat", 1995),
        ("FRIDAY_THE_13TH", "Friday the 13th", 1980),
        ("THE_WIZARD_OF_OZ_75TH", "The Wizard of Oz", 1939),
        ("APOLLO_13_20TH_UPB1", "Apollo 13", 1995),
        ("BLADE_RUNNER_30TH_CE", "Blade Runner", 1982),
        ("PARANORMAN_3D2D_G72", "ParaNorman", 2012),
    ]);
}

#[test]
fn a_season_part_or_disc_number_still_reaches_the_bare_title() {
    confident(&[
        ("BREAKING_BAD_S5_PART2", "Breaking Bad", 2000),
        ("SAMURAI_CHAMPLOO_VOL1", "Samurai Champloo", 2000),
        ("SAMURAI_CHAMPLOO_VOL2_SEASON_1", "Samurai Champloo", 2000),
        ("SAMURAI_CHAMPLOO_VOL2_S1", "Samurai Champloo", 2000),
        ("DUNE_PART1", "Dune", 2000),
        ("HEAT_DISC1OF2", "Heat", 2000),
    ]);
}

// Each of the marked and the bare title is the right one for some label with four codes.
#[test]
fn a_season_named_title_survives_four_packaging_codes() {
    confident(&[
        ("OPEN_SEASON_2_US_BD_UE_SE", "Open Season 2", 2008),
        ("Foo_Season_2_US_BD_UE_SE", "Foo", 2008),
    ]);
}

#[test]
fn a_format_code_run_on_is_no_sequel_number() {
    not_confident(&[
        ("TOY_STORY4K", "Toy Story 4", 2019),
        ("DESPICABLE_ME3D", "Despicable Me 3", 2017),
        ("SPIDER_MAN3D", "Spider Man 3", 2007),
        ("TOY_STORY4KBD3", "Toy Story 4", 2019),
        ("TOY_STORY4K", "Toy", 2001),
        ("TOY_STORY4K", "Toy Story", 1995),
    ]);
    queries("TOY_STORY4K", &["Toy Story4k", "Toy Story"]);
    confident(&[
        ("DUNE_PART2DISC1", "Dune Part 2", 2024),
        ("TOY_STORY3UHD", "Toy Story 3", 2010),
        ("TOY_STORY3DVD1", "Toy Story 3", 2010),
        ("TOY_STORY4D1", "Toy Story 4", 2019),
        ("JOHN_WICK_CHAPTER3D1", "John Wick Chapter 3", 2019),
        ("GAME_OF_THRONES_SEASON3D1", "Game of Thrones", 2011),
        ("LOST_SEASON13D2", "Lost", 2004),
        ("BREAKING_BAD_SEASON5PART2", "Breaking Bad", 2008),
        ("TOY_STORY3BLU_RAY", "Toy Story 3", 2010),
    ]);
}

#[test]
fn a_one_word_sequel_is_asked_with_its_space() {
    confident(&[
        ("CARS2", "Cars 2", 2011),
        ("CARS2_DISC1", "Cars 2", 2011),
        ("CARS2_BD", "Cars 2", 2011),
        ("SHREK2", "Shrek 2", 2004),
        ("APOLLO13", "Apollo 13", 1995),
        ("DISTRICT9", "District 9", 2009),
    ]);
    not_confident(&[("CARS2", "Cars", 2006)]);
    queries("CARS2_BD", &["Cars2 Bd", "Cars2", "Cars 2"]);
    for (label, only) in [
        ("SE7EN", "Se7en"),
        ("Se7en", "Se7en"),
        ("U571", "U571"),
        ("BD3", "Bd3"),
        ("UPT1", "Upt1"),
        ("HDR10", "Hdr10"),
        ("PART2", "Part2"),
        ("S2D1", "S2d1"),
        ("AVATAR4K", "Avatar4k"),
    ] {
        queries(label, &[only]);
    }
}

// A number with a word run onto it may be the title's: peeling it is only a guess.
#[test]
fn a_word_run_onto_its_number_is_the_titles() {
    not_confident(&[
        ("STEP_UP_2THESTREETS", "Step Up", 2006),
        ("Step_Up_2TheStreets", "Step Up", 2006),
        ("ANOTHER_48HRS", "Another", 2001),
        ("2_FAST_2FURIOUS", "2 Fast", 2003),
        ("FRIDAY_THE_13TH", "Friday The", 1980),
        ("FRIDAY_THE_13TH_UE", "Friday The", 1980),
        ("CARS_2BD", "Cars", 2006),
        ("TOY_STORY_2D1", "Toy Story", 1995),
        ("NEXT_3DAYS", "Next", 2007),
        ("LUPIN_2ND_BD1", "Lupin", 2021),
    ]);
}

#[test]
fn a_hyphened_3_d_is_peeled_like_3d() {
    for label in ["AVATAR_3-D", "Avatar 3-D"] {
        queries(label, &["Avatar 3 D", "Avatar"]);
        confident(&[(label, "Avatar", 2009)]);
    }
    queries("ALIEN_3_3-D", &["Alien 3 3 D", "Alien 3"]);
    for label in ["Avatar (3-D)", "AVATAR_(3-D)", "Avatar [3-D]"] {
        assert!(is_asked(label, "Avatar"), "{label}");
        confident(&[(label, "Avatar", 2009)]);
    }
    queries("ALIEN_3_(3-D)", &["Alien 3 (3 D", "Alien 3"]);
    // "3-D" alone is a title, and without the hyphen it may be part 3.
    queries("3-D", &["3 D"]);
    queries("IRON_MAN_3_D", &["Iron Man 3 D"]);
    assert!(!is_asked("IRON_MAN_(3_D)", "Iron Man"));
    not_confident(&[
        ("IRON_MAN_3_D", "Iron Man", 2008),
        ("IRON_MAN_(3_D)", "Iron Man", 2008),
    ]);
}

#[test]
fn an_apostrophe_is_missing_or_a_space_in_a_label() {
    confident(&[
        ("SCHINDLERS_LIST", "Schindler's List", 1993),
        ("PANS_LABYRINTH", "Pan's Labyrinth", 2006),
        ("OCEANS_ELEVEN", "Ocean\u{2019}s Eleven", 2001),
        ("SCHINDLER_S_LIST", "Schindler's List", 1993),
        ("DON_T_BREATHE", "Don't Breathe", 2016),
    ]);
    not_confident(&[("OCEANS_ELEVEN", "Ocean's Twelve", 2004)]);
    let items = [
        film("Ocean's Eleven", "2001-12-07", 1.0),
        film("Oceans Eleven Thousand", "2010-01-01", 99.0),
    ];
    // The candidate list agrees with the automatic pick.
    assert_eq!(pick("Oceans Eleven", &items, false).title, "Ocean's Eleven");
    assert_eq!(
        ranked("Oceans Eleven", &items),
        ["Ocean's Eleven", "Oceans Eleven Thousand"]
    );
    // The name as typed wins over one that differs by an apostrophe.
    let both = [
        result("Ocean's Eleven", 2001, MediaKind::Movie, 1),
        result("Oceans Eleven", 2010, MediaKind::Movie, 2),
    ];
    let of = |results, name| exact_id(results, name, MediaKind::Movie, 0);
    assert_eq!(of(&both[..1], "Oceans Eleven"), Some(1));
    assert_eq!(of(&both[..], "Ocean's Eleven"), Some(1));
}

#[test]
fn a_bracketed_edition_or_format_word_is_peeled() {
    for label in [
        "Avatar (Extended Edition)",
        "Avatar [Extended Edition]",
        "Avatar ( Extended )",
        "AVATAR_(EXTENDED_EDITION)",
        "Avatar (UHD)",
        "Avatar (2009) (Extended Edition)",
        "Avatar (Director's Cut)",
        "Avatar Director\u{2019}s Cut",
        "Avatar Collectors' Edition",
        "AVATAR_DIRECTOR_S_CUT",
    ] {
        assert!(is_asked(label, "Avatar"), "{label}");
        confident(&[(label, "Avatar", 2009)]);
    }
    queries(
        "Avatar (Extended Edition)",
        &["Avatar (extended Edition", "Avatar (extended", "Avatar"],
    );
}

// In brackets a region names which show it is, and "Us?" ends a title: asked, never certain.
#[test]
fn a_bracketed_region_is_asked_not_confident() {
    for (label, title, year) in [
        ("Shameless (UK)", "Shameless", 2011),
        ("SHAMELESS_(US)", "Shameless", 2011),
        ("The Office (US Version)", "The Office", 2005),
        (
            "House of Cards (Special UK Edition)",
            "House of Cards",
            2013,
        ),
    ] {
        let asked = query_variants(label);
        assert!(asked.iter().any(|v| same_title(v, title)), "{label}");
        not_confident(&[(label, title, year)]);
    }
    not_confident(&[("Why Us?", "Why", 2000)]);
}

#[test]
fn a_title_that_holds_a_bracket_keeps_its_words() {
    queries("(500) Days of Summer", &["(500) Days Of Summer"]);
    confident(&[("[REC]", "[REC]", 2007)]);
    for (label, title, year) in [("Rocky (II)", "Rocky", 1976), ("Alien (3)", "Alien", 1979)] {
        not_confident(&[(label, title, year)]);
        assert!(!is_asked(label, title), "{label}");
    }
}

// ── The lookup over those titles ──

#[test]
fn lookup_returns_the_first_confident_variant_else_the_first_fallback() {
    let heat = film("Heat", "1995-12-15", 1.0);
    let wave = |date| ("Heat Ue", film("Heat Wave", date, 1.0));
    for (case, answers, want) in [
        (
            "the exact dated film beats the first guess",
            [wave(""), ("Heat", heat.clone())],
            "Heat",
        ),
        (
            "none confident: the first guess",
            [
                wave("2001-01-01"),
                ("Heat", film("Heated", "2002-02-02", 1.0)),
            ],
            "Heat Wave",
        ),
    ] {
        assert_eq!(title_found("HEAT_UE", &answers, stops), want, "{case}");
    }
    // Nothing for the whole label: the peeled one is asked, and nothing after it.
    assert_eq!(title_found("HEAT_UE", &[("Heat", heat)], nothing), "Heat");
    // An exact title with no year is not confident, but still the guess.
    let undated = look_up("HEAT", &[("Heat", film("Heat", "", 1.0))], stops);
    assert_eq!(undated.unwrap().unwrap().year, 0);
}

#[test]
fn lookup_prefers_the_series_for_a_season_marked_label() {
    let both = [
        film("Longacre", "2003-01-01", 500.0),
        series("Longacre", "2012-01-08", 30.0),
    ];
    for (label, kind) in [
        ("Longacre Season 5", MediaKind::Tv),
        ("Longacre", MediaKind::Movie),
    ] {
        let found = lookup_using(label, |_| hits(&both)).unwrap().unwrap();
        assert_eq!(found.media_type, kind, "{label}");
    }
}

// A failed query is reported, with the guess found so far: the worker sees the failure, the rip
// takes the guess. Only a confident match makes the failure beside the point.
#[test]
fn a_failed_query_is_reported_unless_another_is_confident() {
    assert!(matches!(
        look_up("HEAT_UE", &[], stops),
        Err(LookupFailed(None))
    ));
    assert!(best_effort(look_up("HEAT_UE", &[], stops)).is_none());
    assert!(matches!(look_up("HEAT_UE", &[], nothing), Ok(None)));
    let guess = [("Heat Ue", series("Heat Wave", "2001-01-01", 1.0))];
    let answer = look_up("HEAT_UE", &guess, stops);
    assert!(answer.is_err());
    let guess = best_effort(answer).unwrap();
    assert_eq!(guess.title, "Heat Wave");
    assert_eq!(guess.media_type, MediaKind::Tv);
    let exact = [("Heat Ue", film("Heat", "1995-12-15", 1.0))];
    assert_eq!(title_found("HEAT_UE", &exact, stops), "Heat");
    // A reply without results is no failure.
    let found = lookup_using("HEAT_UE", |q| match q {
        "Heat" => hits(&[film("Heat", "1995-12-15", 1.0)]),
        _ => Ok(json!({})),
    });
    assert_eq!(found.unwrap().unwrap().year, 1995);
}

#[test]
fn a_failed_fetch_stops_the_variant_loop() {
    let calls = std::cell::Cell::new(0);
    let answer = lookup_using("HEAT_UE_BD3", |_| {
        calls.set(calls.get() + 1);
        stops()
    });
    assert_eq!(calls.get(), 1, "one failure must not trigger more requests");
    assert!(matches!(answer, Err(LookupFailed(None))));
}

#[test]
fn a_film_named_like_a_season_is_found_under_its_whole_title() {
    let answers = [
        ("Open Season 2", film("Open Season 2", "2008-01-01", 1.0)),
        ("Open", film("Open", "2011-01-01", 1.0)),
    ];
    let found = title_found("OPEN_SEASON_2", &answers, stops);
    assert_eq!(found, "Open Season 2");
    confident(&[("OPEN_SEASON_2", "Open Season 2", 2008)]);
    queries(
        "LONGACRE_SEASON_5_DISC_2",
        &["Longacre Season 5", "Longacre"],
    );
}

// The title asked with its season marker is an extra query: its loose hit or its failure must
// not displace what the show's own title answers.
#[test]
fn a_season_label_takes_the_shortened_titles_guess() {
    for full in [
        hits(&[series("Law And Order Marathon", "2001-01-01", 1.0)]),
        Err(Failure::Next),
    ] {
        let full = std::cell::Cell::new(Some(full));
        let found = lookup_using("LAW_AND_ORDER_SEASON_5", |q| match q {
            "Law And Order Season 5" => full.take().unwrap(),
            "Law And Order" => hits(&[series("Law And Order UK", "2009-01-01", 1.0)]),
            _ => stops(),
        });
        assert_eq!(found.unwrap().unwrap().title, "Law And Order UK");
    }
}

// An all-caps label cannot tell a code from a title's last word: the shortened title is asked and
// offered as a guess, and ends the search, but is never certain.
#[test]
fn an_all_caps_label_is_not_confidently_shortened() {
    not_confident(&[
        ("STAR_TREK_TMP", "Star Trek", 2009),
        ("X_MEN_DOFP", "X-Men", 2000),
        ("SPIDERMAN_FAR_FROM_HOME", "Spiderman", 2002),
    ]);
    confident(&[
        ("HEAT_UE", "Heat", 1995),
        ("THE_THING_WS", "The Thing", 1982),
        ("THE_THING_FS", "The Thing", 1982),
        ("THE_THING_PAL", "The Thing", 1982),
        ("Some Film XYZ", "Some Film", 2001),
    ]);
    let short = ("Star Trek", film("Star Trek", "2009-01-01", 1.0));
    let memories = film("Star Trek Memories", "2001-01-01", 1.0);
    for (case, whole) in [("no hit", hits(&[])), ("a loose hit", hits(&[memories]))] {
        let whole = std::cell::Cell::new(Some(whole));
        let found = lookup_using("STAR_TREK_TMP", |q| match q {
            "Star Trek Tmp" => whole.take().unwrap(),
            q if q == short.0 => hits(std::slice::from_ref(&short.1)),
            _ => stops(),
        });
        assert_eq!(found.unwrap().unwrap().title, "Star Trek", "{case}");
    }
}

#[test]
fn a_sequel_is_looked_up_under_its_own_number() {
    let seen = std::cell::RefCell::new(Vec::new());
    let found = lookup_using("DUNE_PART2", |q| {
        seen.borrow_mut().push(q.to_string());
        match q {
            "Dune" => hits(&[film("Dune", "2021-09-15", 1.0)]),
            _ => nothing(),
        }
    });
    assert_eq!(seen.into_inner(), ["Dune Part2", "Dune Part 2"]);
    assert!(found.unwrap().is_none());
}

// A "3D" that TMDB's title holds is the title's: that film is the guess, for review. One it does
// not echo is the packaging's.
#[test]
fn a_3d_title_is_not_filed_as_the_first_film() {
    let game_over = "Spy Kids 3-D: Game Over";
    for (label, whole) in [
        ("SPY_KIDS_3D", "Spy Kids 3d"),
        ("SPY_KIDS_3-D", "Spy Kids 3 D"),
    ] {
        let answers = [
            (whole, film(game_over, "2003-07-25", 1.0)),
            ("Spy Kids", film("Spy Kids", "2001-03-30", 1.0)),
        ];
        assert_eq!(title_found(label, &answers, stops), game_over, "{label}");
    }
    not_confident(&[("SPY_KIDS_3D", game_over, 2003)]);
    confident(&[
        ("JAWS_3D", "Jaws 3-D", 1983),
        ("SPY_KIDS_3D_GAME_OVER", game_over, 2003),
    ]);
    let heat = [
        ("Heat 3d", film("Heat Wave 3D", "2011-01-01", 1.0)),
        ("Heat", film("Heat", "1995-12-15", 1.0)),
    ];
    assert_eq!(title_found("HEAT_3D", &heat, stops), "Heat");
}
