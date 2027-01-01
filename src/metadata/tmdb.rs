//! TMDB lookup and episode naming. The API key travels in each request's URL. This module never
//! logs it, but `ureq` and `ureq_proto` write whole requests, key included, through the `log`
//! facade at TRACE: a front end that captures `log` must keep those two targets below TRACE.

use crate::metadata::MediaKind;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TmdbResult {
    pub title: String,
    pub year: u16,
    pub poster_url: String,
    pub overview: String,
    #[serde(default, deserialize_with = "crate::metadata::lenient")]
    pub media_type: MediaKind,
    /// TMDB numeric id for this match (0 = unknown). Carried so a consumer —
    /// autorip's own metadata enrichment, or kdb resolving a volume id via
    /// [`lookup`] — can fetch anything else it wants straight from TMDB by id,
    /// without re-searching. `serde(default)` so markers written before this
    /// field existed still deserialize.
    #[serde(default)]
    pub tmdb_id: u64,
}

/// TMDB naming client. Diagnostics go to the caller's normal engine sink.
/// It never selects disc titles or changes their playback ranges.
pub struct Client<'a> {
    api_key: &'a str,
    sink: &'a dyn crate::Sink,
    problem: std::cell::Cell<Option<Problem>>,
    bad_key_warned: std::cell::Cell<Option<std::time::Instant>>,
}

/// Why TMDB did not answer, in terms an operator can act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    /// HTTP 401: the API key is wrong.
    BadKey,
    /// HTTP 429: too many requests; a later one may work.
    Busy,
    /// Any other HTTP error status.
    Http(u16),
    /// No whole answer: offline, DNS, firewall, TLS, a timeout or a lost connection.
    Offline,
    /// An answer that is not what TMDB sends.
    Unreadable,
}

impl<'a> Client<'a> {
    pub fn new(api_key: &'a str, sink: &'a dyn crate::Sink) -> Self {
        Self {
            api_key,
            sink,
            problem: std::cell::Cell::new(None),
            bad_key_warned: std::cell::Cell::new(None),
        }
    }
    pub fn lookup(&self, label: &str) -> Result<Option<TmdbResult>, LookupFailed> {
        self.problem.set(None);
        lookup_with(label, self)
    }
    pub fn search(&self, query: &str, limit: usize) -> Vec<TmdbResult> {
        self.problem.set(None);
        search_with(query, limit, self)
    }
    pub fn season_episodes(&self, tv_id: u64, season: u16) -> Vec<Episode> {
        self.problem.set(None);
        season_episodes_with(tv_id, season, self)
    }
    /// Whether TMDB accepts the API key.
    pub fn check_key(&self) -> Result<(), Problem> {
        self.problem.set(None);
        let url = format!(
            "{}/3/configuration?api_key={}",
            api_base(),
            urlencoded(self.api_key)
        );
        let reply = fetch_url_checked(&url, "configuration", self);
        let _ = shaped(reply, self, |json| json["images"].is_object());
        self.problem().map_or(Ok(()), Err)
    }
    /// Why a request of the last call failed; `None` when TMDB answered them all, so an
    /// empty result really is "no match". With an empty API key only [`Self::check_key`] asks
    /// TMDB: the other calls return nothing found and leave this `None`.
    pub fn problem(&self) -> Option<Problem> {
        self.problem.get()
    }
}

/// Where TMDB serves posters from: every `poster_url` starts so, and [`poster`] fetches no other.
const POSTER_BASE: &str = "https://image.tmdb.org/t/p/";

// Largest poster kept; a w154 JPEG is about 10 KB.
const MAX_POSTER_BYTES: u64 = 1024 * 1024;

// The thumbnail-size (w154) address of a result's `poster_url` (w300), or `None` for
// anything not on TMDB's image host.
fn thumbnail_url(poster_url: &str) -> Option<String> {
    let (_, file) = poster_url.strip_prefix(POSTER_BASE)?.split_once('/')?;
    (!file.is_empty()).then(|| format!("{POSTER_BASE}w154/{file}"))
}

// JPEG or PNG by its leading bytes, so nothing else reaches a platform image decoder.
fn is_image(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xFF, 0xD8, 0xFF]) || bytes.starts_with(b"\x89PNG\r\n\x1a\n")
}

/// A result's poster as a small JPEG or PNG file, or `None` when it has none or it could not
/// be fetched. Posters are public: no key is sent.
pub fn poster(result: &TmdbResult) -> Option<Vec<u8>> {
    fetch_poster(&thumbnail_url(&result.poster_url)?)
}

// The image at `url`, or `None` for anything else: an error, an oversized body, another type.
fn fetch_poster(url: &str) -> Option<Vec<u8>> {
    let resp = AGENT.get(url).call().ok()?;
    let bytes = read_capped_bytes(resp.into_body().into_reader(), MAX_POSTER_BYTES).ok()?;
    is_image(&bytes).then_some(bytes)
}

/// Identify a disc label without a front-end diagnostic sink.
/// With an empty `api_key` nothing is asked and nothing is found.
pub fn lookup(label: &str, api_key: &str) -> Result<Option<TmdbResult>, LookupFailed> {
    Client::new(api_key, &crate::NoopSink).lookup(label)
}
/// Search naming candidates without a front-end diagnostic sink.
/// With an empty `api_key` nothing is asked and nothing is found.
pub fn search(query: &str, api_key: &str, limit: usize) -> Vec<TmdbResult> {
    Client::new(api_key, &crate::NoopSink).search(query, limit)
}
/// Fetch episode names and numbers without a front-end diagnostic sink.
/// With an empty `api_key` nothing is asked and nothing is found.
pub fn season_episodes(tv_id: u64, season: u16, api_key: &str) -> Vec<Episode> {
    Client::new(api_key, &crate::NoopSink).season_episodes(tv_id, season)
}

// Shared agent for all TMDB calls: ureq sets NO connect/read timeout by default, so a hung
// connection would wedge the rip thread or a web handler indefinitely. The body gets its own
// bound: headers arriving in time says nothing about a body that then stalls.
static AGENT: std::sync::LazyLock<ureq::Agent> =
    std::sync::LazyLock::new(|| build_agent(std::time::Duration::from_secs(10)));

fn build_agent(recv_body: std::time::Duration) -> ureq::Agent {
    let config = ureq::config::Config::builder()
        // Past what the system's own retries take by default (glibc: 28 s for three servers).
        .timeout_resolve(Some(std::time::Duration::from_secs(30)))
        .timeout_connect(Some(std::time::Duration::from_secs(5)))
        .timeout_recv_response(Some(std::time::Duration::from_secs(10)))
        .timeout_recv_body(Some(recv_body))
        // Follow NO redirects: the URL carries the operator's api_key, which a 3xx (TMDB tampered
        // on-path) would hand to an arbitrary host. The 3xx comes back as the reply and is no TMDB
        // answer: `Problem::Unreadable`, a failed lookup.
        .max_redirects(0)
        .build();
    ureq::Agent::new_with_config(config)
}

// API origin. Tests point it at a loopback server (per thread).
#[cfg(not(test))]
fn api_base() -> &'static str {
    "https://api.themoviedb.org"
}
#[cfg(test)]
thread_local! {
    pub(super) static TEST_API_BASE: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}
#[cfg(test)]
fn api_base() -> String {
    TEST_API_BASE
        .with(|b| b.borrow().clone())
        .unwrap_or_else(|| "https://api.themoviedb.org".to_string())
}

// Build the `search/multi` URL. Both `api_key` and `query` are percent-encoded:
// a stray space/&/#/= in a copy-pasted key would otherwise yield a malformed
// or silently-wrong URL, and `query` is untrusted disc-label content.
fn search_multi_url(query: &str, api_key: &str) -> String {
    format!(
        "{}/3/search/multi?api_key={}&query={}&page=1",
        api_base(),
        urlencoded(api_key),
        urlencoded(query)
    )
}

// Cap on the TMDB response body we'll buffer. A real `search/multi` response
// is tens of KB; 2 MiB is generous headroom. Bounding it stops a hostile or
// broken endpoint from streaming an unbounded body into memory (DoS).
const MAX_TMDB_BYTES: u64 = 2 * 1024 * 1024;

/// The error of a body over its cap.
#[derive(Debug)]
struct OverCap;

impl std::fmt::Display for OverCap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("tmdb response exceeded size cap")
    }
}

impl std::error::Error for OverCap {}

// Read at most `cap` bytes, rejecting anything over: an oversized body reads `cap+1` bytes
// successfully then fails the boundary check below, rather than being silently truncated.
fn read_capped_bytes(reader: impl std::io::Read, cap: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    let mut buf = Vec::new();
    reader.take(cap + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > cap {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            OverCap,
        ));
    }
    Ok(buf)
}

/// Read at most `MAX_TMDB_BYTES` from the response body, rejecting anything
/// over the cap, then parse as JSON.
fn read_capped_json(resp: ureq::http::Response<ureq::Body>) -> std::io::Result<serde_json::Value> {
    let buf = read_capped_bytes(resp.into_body().into_reader(), MAX_TMDB_BYTES)?;
    serde_json::from_slice(&buf)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

// Whether a [`read_capped_json`] failure is the reply's content (over the cap, not JSON, broken
// framing or compression) rather than the connection under it (reset, cut off, timed out).
fn is_unreadable(e: &std::io::Error) -> bool {
    use std::io::ErrorKind::{InvalidData, InvalidInput};
    let Some(cause) = e.get_ref() else {
        return false;
    };
    match cause.downcast_ref::<ureq::Error>() {
        Some(ureq::Error::Protocol(_)) => true,
        // The decoder also wraps a read error of the connection it decodes.
        Some(ureq::Error::Decompress(_, e)) => matches!(e.kind(), InvalidData | InvalidInput),
        Some(_) => false,
        None => cause.is::<OverCap>() || cause.is::<serde_json::Error>(),
    }
}

// Run a `search/multi` request via the shared timeout-bounded AGENT. Splits
// out 401 (bad key, throttled warning) from other status/transport errors
// instead of collapsing every failure to "no results", hiding the cause.
fn fetch_multi(query: &str, client: &Client) -> Fetched {
    let reply = fetch_url_checked(&search_multi_url(query, client.api_key), query, client);
    shaped(reply, client, |json| json["results"].is_array())
}

/// Why a fetch failed, as far as the query-variant loop cares.
#[derive(Debug, PartialEq)]
enum Failure {
    /// No other query can fix it (transport, 401, 429, 5xx): stop asking.
    Stop,
    /// Specific to this query (other 4xx, unreadable body): a peeled one may match.
    Next,
}

type Fetched = Result<serde_json::Value, Failure>;

fn status_failure(code: u16) -> Failure {
    if matches!(code, 401 | 429 | 500..=599) {
        Failure::Stop
    } else {
        Failure::Next
    }
}

// `reply` when it `is_tmdbs`, else a failure with its cause kept: a captive portal or proxy
// can answer any request with JSON of its own.
fn shaped(
    reply: Fetched,
    client: &Client,
    is_tmdbs: impl FnOnce(&serde_json::Value) -> bool,
) -> Fetched {
    let json = reply?;
    if is_tmdbs(&json) {
        return Ok(json);
    }
    tracing::warn!("tmdb: the response is JSON, but not a TMDB answer");
    client.sink.log(
        crate::Level::Warn,
        "TMDB: the response is not a TMDB answer",
    );
    client.problem.set(Some(Problem::Unreadable));
    Err(Failure::Next)
}

// One request; a failure's cause is kept on `client` for [`Client::problem`].
fn fetch_url_checked(url: &str, query: &str, client: &Client) -> Fetched {
    let query = crate::mux::log_safe(query);
    let sink = client.sink;
    let failed = |problem, failure| {
        client.problem.set(Some(problem));
        Err(failure)
    };
    // Do NOT log `e` directly: the URL has the api_key in its query string, and `BadUri`'s
    // Display still prints the rejected URI, so masking stays even though ureq 3 is URL-free
    // elsewhere.
    let offline = |e: &ureq::Error, what: &str| {
        let error_kind = super::transport_error_kind(e);
        tracing::warn!(query = %query, error_kind = %error_kind, "tmdb: {what} (network/transport)");
        sink.log(
            crate::Level::Warn,
            &format!("TMDB: {what} (network/transport: {error_kind})"),
        );
        failed(Problem::Offline, Failure::Stop)
    };
    match AGENT.get(url).call() {
        Ok(resp) => match read_capped_json(resp) {
            Ok(json) => Ok(json),
            Err(e) if !is_unreadable(&e) => offline(&e.into(), "response could not be read"),
            Err(e) => {
                tracing::warn!(query = %query, error = %e, "tmdb: response was not valid JSON");
                sink.log(
                    crate::Level::Warn,
                    "TMDB: response could not be read or parsed",
                );
                failed(Problem::Unreadable, Failure::Next)
            }
        },
        Err(ureq::Error::StatusCode(401)) => {
            warn_bad_key_throttled(client);
            failed(Problem::BadKey, Failure::Stop)
        }
        Err(ureq::Error::StatusCode(code)) => {
            tracing::warn!(query = %query, status = code, "tmdb: HTTP error status");
            sink.log(
                crate::Level::Warn,
                &format!("TMDB: HTTP error status {code}"),
            );
            let problem = match code {
                429 => Problem::Busy,
                code => Problem::Http(code),
            };
            failed(problem, status_failure(code))
        }
        Err(e) => offline(&e, "request failed"),
    }
}

/// One-per-minute warning, per client, that the configured TMDB API key was rejected.
fn warn_bad_key_throttled(client: &Client) {
    let now = std::time::Instant::now();
    let recent = |at| now.duration_since(at) < std::time::Duration::from_secs(60);
    if client.bad_key_warned.get().is_some_and(recent) {
        return;
    }
    client.bad_key_warned.set(Some(now));
    tracing::warn!("tmdb: API key rejected (HTTP 401)");
    client
        .sink
        .log(crate::Level::Warn, "TMDB API key rejected (HTTP 401)");
}

/// Resolve a RAW disc volume `label` to a TMDB movie/TV entry. Cleaning and fallback
/// trimming live here, so the lookup and the auto-file gate ([`is_confident_match`]) never
/// disagree on what was searched: the cleaned label, then, with no confident match, with
/// junk-shaped trailing tokens peeled one at a time (`query_variants`). Returns the first
/// exact title with an agreeing year, else the best guess; a failed query with no
/// confident match is an error, not "no match".
fn lookup_with(label: &str, client: &Client) -> Result<Option<TmdbResult>, LookupFailed> {
    if client.api_key.is_empty() {
        return Ok(None);
    }
    lookup_using(label, |variant| fetch_multi(variant, client))
}

/// TMDB could not be asked (network, HTTP or response failure), as opposed to "no match".
/// Carries the best non-confident guess the queries that did answer found.
#[derive(Debug)]
pub struct LookupFailed(pub Option<TmdbResult>);

/// The lookup's answer for a caller that must not wait on TMDB: a failed query still
/// yields the best guess found.
pub fn best_effort(found: Result<Option<TmdbResult>, LookupFailed>) -> Option<TmdbResult> {
    found.unwrap_or_else(|failed| failed.0)
}

// The best result whose title goes on after the "3D" that ends `query` ("Spy Kids 3-D: Game
// Over"), of the years asked for: the 3D is then the title's, not the packaging's.
fn title_past_3d(
    query: &str,
    results: &[serde_json::Value],
    prefer_tv: bool,
    years: &[u16],
) -> Option<TmdbResult> {
    let want = norm(query);
    if !want.ends_with(" 3d") {
        return None;
    }
    let head = format!("{want} ");
    let longer: Vec<serde_json::Value> = results
        .iter()
        .filter(|v| {
            parse_result(v).is_some_and(|(r, _)| {
                year_matches(r.year, years) && norm(&r.title).starts_with(&head)
            })
        })
        .cloned()
        .collect();
    pick_best(query, &longer, prefer_tv, years)
}

// `lookup`'s variant loop over any `search/multi` source.
fn lookup_using(
    label: &str,
    fetch: impl Fn(&str) -> Fetched,
) -> Result<Option<TmdbResult>, LookupFailed> {
    // A separator-only label yields no query variants; short-circuit rather
    // than firing `query=&...` (TMDB answers HTTP 422). A season marker
    // ("… Season 5") means TV — bias the pick so it can't be outranked.
    let prefer_tv = season_from_label(label).is_some();
    let (_, years) = strip_paren_year(label);
    // A loose hit, and whether its query kept the label's season marker.
    let mut fallback: Option<(TmdbResult, bool)> = None;
    let mut failed = false;
    for variant in query_variants(label) {
        if variant.trim().is_empty() {
            continue;
        }
        // The title with its marker is an extra query: the one without still answers for it.
        let marked = strip_trailing_season(&variant.to_lowercase()).is_some();
        let resp = match fetch(&variant) {
            Ok(resp) => resp,
            Err(Failure::Stop) => {
                failed = true;
                break;
            }
            Err(Failure::Next) => {
                failed |= !marked;
                continue;
            }
        };
        let Some(results) = resp["results"].as_array() else {
            failed |= !marked;
            continue;
        };
        if let Some(best) = pick_best(&variant, results, prefer_tv, &years) {
            // An exact title ends the search, confident or not: shorter ones only guess worse.
            if year_matches(best.year, &years) && same_title(&best.title, &variant) {
                return Ok(Some(best));
            }
            if fallback
                .as_ref()
                .is_none_or(|&(_, kept_marked)| kept_marked && !marked)
            {
                fallback = Some((best, marked));
            }
        }
        // No shorter title is asked then: the longer one is the guess, for review.
        if let Some(longer) = title_past_3d(&variant, results, prefer_tv, &years) {
            fallback = Some((longer, marked));
            break;
        }
    }
    match fallback.map(|(best, _)| best) {
        Some(best) if is_confident_match(label, &best.title, best.year) => Ok(Some(best)),
        found if failed => Err(LookupFailed(found)),
        found => Ok(found),
    }
}

/// Normalize a title for comparison: lowercase, every run of non-alphanumerics
/// collapses to one space, trimmed. So "Top Gun: Maverick" and the disc label
/// "Top Gun Maverick" both become "top gun maverick".
/// "3-D" and "3D" are one word.
fn norm(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut sep = true; // leading: suppress a leading space
    for c in s.chars() {
        // Unicode-aware: keep accented letters/digits (so "Amélie" and
        // "Pokémon" can match exactly) instead of stripping all non-ASCII.
        if c.is_alphanumeric() {
            out.extend(c.to_lowercase());
            sep = false;
        } else if !sep {
            out.push(' ');
            sep = true;
        }
    }
    // "3-D" in a title is "3D" in a label.
    let spaced = format!(" {} ", out.trim_end());
    spaced.replace(" 3 d ", " 3d ").trim().to_string()
}

// The apostrophes a title may carry.
const APOSTROPHES: [char; 4] = ['\'', '\u{2018}', '\u{2019}', '\u{02BC}'];

// Whether `a` and `b` are one title. A label has no apostrophe: "Schindler's" is SCHINDLERS
// there, or SCHINDLER_S.
fn same_title(a: &str, b: &str) -> bool {
    let joined = |s: &str| norm(&s.replace(APOSTROPHES, ""));
    norm(a) == norm(b) || joined(a) == joined(b)
}

/// Is the resolved `title`/`year` a CONFIDENT match for the disc `label`?
///
/// Requires a nonzero year agreeing with every parenthesized four-digit year in the RAW label,
/// and an exact normalized title match to its cleaned label or a variant with only certain
/// packaging words trimmed. Conflicting explicit years are never confident. Non-confident
/// matches (or those overwriting an existing file) are held for operator review.
pub fn is_confident_match(label: &str, title: &str, year: u16) -> bool {
    let (_, years) = strip_paren_year(label);
    year_matches(year, &years)
        && peeled_variants(label, true)
            .iter()
            .any(|v| same_title(v, title))
}

fn year_matches(year: u16, explicit_years: &[u16]) -> bool {
    year > 0 && explicit_years.iter().all(|&explicit| explicit == year)
}

/// The one result a typed name names: exactly one of `kind` whose title is `name` (as
/// `is_confident_match` compares titles), and of `year` when the operator gave one.
/// Two remakes or a name no title carries leave it a plain name.
pub fn exact_match<'a>(
    results: &'a [TmdbResult],
    name: &str,
    kind: MediaKind,
    year: u16,
) -> Option<&'a TmdbResult> {
    let named = |same: fn(&str, &str) -> bool| {
        let mut hits = results.iter().filter(|r| {
            r.media_type == kind && same(&r.title, name) && (year == 0 || r.year == year)
        });
        let hit = hits.next()?;
        Some(hits.next().is_none().then_some(hit))
    };
    // The name as typed first: one that differs by an apostrophe counts only when none has it.
    named(|a, b| norm(a) == norm(b))
        .or_else(|| named(same_title))
        .flatten()
}

/// Return up to `limit` candidate matches for `query`, best first (exact dated
/// title → dated → popularity). Powers the "needs review" correction picker.
fn search_with(query: &str, limit: usize, client: &Client) -> Vec<TmdbResult> {
    if client.api_key.is_empty() || query.trim().is_empty() {
        return Vec::new();
    }
    let Ok(json) = fetch_multi(query, client) else {
        return Vec::new();
    };
    let Some(results) = json["results"].as_array() else {
        return Vec::new();
    };
    rank_search_results(query, results, limit)
}

// The pure ranking half of `search`: parse every movie/tv entry, sort exact-dated-match first,
// dated second, popularity as tiebreaker, cap at `limit`.
fn rank_search_results(
    query: &str,
    results: &[serde_json::Value],
    limit: usize,
) -> Vec<TmdbResult> {
    let mut parsed: Vec<(TmdbResult, f64, bool)> = results
        .iter()
        .filter_map(parse_result)
        .map(|(r, pop)| {
            let exact = r.year > 0 && same_title(&r.title, query);
            (r, pop, exact)
        })
        .collect();
    parsed.sort_by(|a, b| {
        b.2.cmp(&a.2) // exact first
            .then((b.0.year > 0).cmp(&(a.0.year > 0))) // then dated
            .then(b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal)) // then popularity
    });
    parsed.into_iter().take(limit).map(|(r, _, _)| r).collect()
}

// Choose the best entry from a TMDB `search/multi` response: keep only movie/TV entries, prefer
// ones with a release year, break ties on popularity.
fn pick_best(
    query: &str,
    results: &[serde_json::Value],
    prefer_tv: bool,
    years: &[u16],
) -> Option<TmdbResult> {
    let named = !norm(query).is_empty();
    // Rank exact title with the requested year first, then the original
    // (exact, dated, tv_preferred, popularity) order for best-effort guesses.
    let key = |cand: &TmdbResult, pop: f64| {
        let exact = cand.year > 0 && named && same_title(&cand.title, query);
        (
            u8::from(exact) + u8::from(exact && year_matches(cand.year, years)),
            cand.year > 0,
            prefer_tv && cand.media_type.is_tv(),
            pop,
        )
    };
    let mut best: Option<(TmdbResult, (u8, bool, bool, f64))> = None;
    for v in results {
        let Some((cand, popularity)) = parse_result(v) else {
            continue;
        };
        let k = key(&cand, popularity);
        let better = best.as_ref().is_none_or(|(_, bk)| k > *bk);
        if better {
            best = Some((cand, k));
        }
    }
    best.map(|(r, _)| r)
}

/// Parse one `search/multi` result into a `TmdbResult` + its popularity.
/// Returns `None` for non-movie/TV entries (people, collections) and for
/// entries missing a usable title.
fn parse_result(v: &serde_json::Value) -> Option<(TmdbResult, f64)> {
    // Default to "" (not "movie") so an entry that is missing media_type is
    // rejected by the guard below rather than silently admitted as a movie.
    let media_type = v["media_type"].as_str().unwrap_or("");
    if media_type != "movie" && media_type != "tv" {
        return None;
    }
    let kind = MediaKind::parse(media_type);
    let title = v
        .get(if kind.is_tv() { "name" } else { "title" })?
        .as_str()?
        .to_string();
    if title.is_empty() {
        return None;
    }
    let date = v
        .get(if kind.is_tv() {
            "first_air_date"
        } else {
            "release_date"
        })
        .and_then(|d| d.as_str())
        .unwrap_or("");
    let year: u16 = date.get(..4).and_then(|y| y.parse().ok()).unwrap_or(0);
    // TMDB poster_path is always a host-absolute path ("/abc.jpg"). Guard
    // the leading slash so a slashless or unexpected value can't produce a
    // malformed/host-relative image URL — keeps the empty-path behavior.
    let poster = v["poster_path"]
        .as_str()
        .filter(|p| p.starts_with('/'))
        .map(|p| format!("{POSTER_BASE}w300{p}"))
        .unwrap_or_default();
    let overview = v["overview"].as_str().unwrap_or("").to_string();
    let tmdb_id = v["id"].as_u64().unwrap_or(0);
    Some((
        TmdbResult {
            title,
            year,
            poster_url: poster,
            overview,
            media_type: kind,
            tmdb_id,
        },
        v["popularity"].as_f64().unwrap_or(0.0),
    ))
}

// Strip and retain all parenthesized four-digit years; bare title numbers stay.
// Char-based so a multibyte label never panics.
fn strip_paren_year(s: &str) -> (String, Vec<u16>) {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut years = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        // Match "(dddd)" exactly: '(' then 4 ASCII digits then ')'.
        if chars[i] == '('
            && i + 5 < chars.len()
            && chars[i + 5] == ')'
            && chars[i + 1..i + 5].iter().all(|c| c.is_ascii_digit())
        {
            years.push(
                chars[i + 1..i + 5]
                    .iter()
                    .fold(0, |year, c| year * 10 + (*c as u16 - u16::from(b'0'))),
            );
            i += 6; // skip the whole "(dddd)" group
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    (out, years)
}

/// Clean a disc label for TMDB search: "AURORA_DRIFT_TWO" -> "Aurora Drift Two"
/// Strips common disc suffixes like "4K Ultra HD", "Blu-ray", "DVD", etc., and
/// a parenthesized release year (see `strip_paren_year`), and peels a trailing
/// season marker ("Season 5") so a series disc resolves to the show title.
pub fn clean_title(label: &str) -> String {
    clean_label(label, true)
}

// [`clean_title`], keeping a trailing season marker unless `peel_season`.
fn clean_label(label: &str, peel_season: bool) -> String {
    let s = label.replace(['_', '-'], " ");
    let s = strip_paren_year(&s).0;

    // Strip common disc format suffixes (case-insensitive)
    let suffixes = [
        "4k ultra hd",
        "4k uhd",
        "ultra hd",
        "blu ray",
        "bluray",
        "dvd",
    ];
    // Search AND slice the SAME (lowercased) string: `to_lowercase()` can
    // change byte length, so an offset in `lower` may not index into `s`.
    // Strip only END-anchored suffixes, never embedded; repeat to peel groups.
    let lower = s.to_lowercase();
    let mut clipped = lower.as_str();
    loop {
        // Trim trailing whitespace AND non-alphanumeric junk (™/®, punctuation)
        // before testing the END-anchor: retail labels carry such trailing
        // chars ("Ultra HD™"), and whitespace-only trimming left it un-anchored.
        let trimmed = clipped.trim_end_matches(|c: char| !c.is_alphanumeric());
        let mut next: Option<&str> = None;
        for suffix in &suffixes {
            if let Some(pos) = trimmed.rfind(suffix)
                && pos + suffix.len() == trimmed.len()
            {
                next = Some(&trimmed[..pos]);
                break;
            }
        }
        // Also peel a trailing season marker ("Season 5") so a series disc
        // resolves to the base show title, only when no format suffix
        // matched this round — the two peels interleave across the loop.
        if next.is_none() {
            next = peel_season
                .then(|| strip_trailing_season(trimmed))
                .flatten()
                .or_else(|| strip_trailing_disc(trimmed));
        }
        match next {
            Some(rest) => clipped = rest,
            None => {
                clipped = trimmed;
                break;
            }
        }
    }
    let trimmed = clipped.trim();

    trimmed
        .split_whitespace()
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                None => String::new(),
                Some(c) => c.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// Unambiguous TV season markers. A trailing "<word> <number>" of one of these is peeled by
// `clean_title` so a series disc resolves to the base show title.
const SEASON_WORDS: &[&str] = &["season", "series", "saison", "staffel", "seizoen"];
const DISC_WORDS: &[&str] = &["disc", "disk"];

// If `s` (lowercased, trailing-junk-trimmed) ends with a season marker like "season 5", `s`
// without it. The number is required ("Silly Season" stays) and in the range
// `season_from_label` accepts, so a label never loses a marker that is not read as TV.
fn strip_trailing_season(s: &str) -> Option<&str> {
    strip_trailing_word_number(s, SEASON_WORDS)
}

// Same for a trailing "disc N"/"disk N", in the range `disc_from_label` accepts.
fn strip_trailing_disc(s: &str) -> Option<&str> {
    strip_trailing_word_number(s, DISC_WORDS)
}

// A season or disc number: 1 to 99.
fn in_range(digits: &str) -> Option<u16> {
    digits.parse().ok().filter(|n| (1..=99).contains(n))
}

fn strip_trailing_word_number<'a>(s: &'a str, words: &[&str]) -> Option<&'a str> {
    let digits_start = s.trim_end_matches(|c: char| c.is_ascii_digit());
    if digits_start.len() == s.len() || in_range(&s[digits_start.len()..]).is_none() {
        return None; // no trailing digits, or out of range
    }
    let head = digits_start.trim_end(); // strip the space(s) before the number
    for word in words {
        if let Some(pos) = head.rfind(word)
            && pos + word.len() == head.len()
            // Must be a whole word: start of string or a non-alphanumeric before it.
            && (pos == 0 || !head[..pos].ends_with(|c: char| c.is_alphanumeric()))
        {
            return Some(head[..pos].trim_end());
        }
    }
    None
}

/// Parse a TV season number from a disc `label`: "Longacre Season 5 Disc 2"
/// → 5, "GAMEOFTHRONES_S3_DISC1" → 3. Returns 1..=99, else `None`.
///
/// A season marker is the signal that a disc is TV rather than a film, and the
/// number is what the mover uses to place the rip under `Show (Year)/Season NN/`.
/// Recognizes the spelled-out `SEASON_WORDS` followed by a number, or a
/// compact `S<n>` token, alone or joined to the disc (`S2D3`).
pub fn season_from_label(label: &str) -> Option<u16> {
    number_after_word(label, SEASON_WORDS)
        .or_else(|| joined_season_disc(label).map(|(season, _)| season))
        .or_else(|| compact_token_number(label, &["s"]))
}

/// Parse a disc number from a `label`: "… Disc 2" → 2, "GOT_S3_D4" → 4,
/// "BD1" → 1, "S2D3" → 3. Returns 1..=99, else `None`. Used to sequence a multi-disc set.
/// A capacity code ("BD50") is no disc number.
pub fn disc_from_label(label: &str) -> Option<u16> {
    number_after_word(label, DISC_WORDS)
        .or_else(|| joined_season_disc(label).and_then(|(_, disc)| disc))
        .or_else(|| {
            label
                .split([' ', '_', '-', '.', ':'])
                .filter(|tok| !CAPACITY_CODES.contains(&tok.to_lowercase().as_str()))
                .find_map(|tok| compact_token_number(tok, DISC_PREFIXES))
        })
}

const DISC_PREFIXES: &[&str] = &["disc", "disk", "bd", "d"];

// A disc's capacity in GB, never its number.
const CAPACITY_CODES: &[&str] = &["bd25", "bd50", "bd66"];

// The season and disc that one token joins: "S2D3", "S01D02", "SEASON2DISC3". "S2BD50" has no disc.
fn joined_season_disc(label: &str) -> Option<(u16, Option<u16>)> {
    label.split([' ', '_', '-', '.', ':']).find_map(|tok| {
        let low = tok.to_lowercase();
        let rest = (SEASON_WORDS.iter().find_map(|word| low.strip_prefix(word)))
            .or_else(|| low.strip_prefix('s'))?;
        let tail = rest.trim_start_matches(|c: char| c.is_ascii_digit());
        let season = in_range(&rest[..rest.len() - tail.len()])?;
        let disc = compact_token_number(tail, DISC_PREFIXES)?;
        Some((season, (!CAPACITY_CODES.contains(&tail)).then_some(disc)))
    })
}

/// The number immediately following any of `words` in `s` (case-insensitive,
/// tolerating `_ - . :` separators): "Season 5" → 5, "series2" → 2. 1..=99.
fn number_after_word(s: &str, words: &[&str]) -> Option<u16> {
    let low = s.to_lowercase();
    for word in words {
        let mut from = 0;
        while let Some(rel) = low[from..].find(word) {
            let pos = from + rel;
            // "Offseason 3" is a word, not a marker. A show's name run into the marker counts.
            let head = &low[..pos];
            let joined = &head[head.trim_end_matches(char::is_alphanumeric).len()..];
            let compound = matches!(joined, "off" | "post" | "pre" | "mid");
            let digits: String = low[pos + word.len()..]
                .trim_start_matches([' ', '_', '-', '.', ':'])
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if !compound && let Some(n) = in_range(&digits) {
                return Some(n);
            }
            from = pos + word.len();
        }
    }
    None
}

/// A compact standalone token `<prefix><digits>` — "S3", "D2", "BD1", "DISC1".
fn compact_token_number(s: &str, prefixes: &[&str]) -> Option<u16> {
    for tok in s.split([' ', '_', '-', '.', ':']) {
        let low = tok.to_lowercase();
        for pfx in prefixes {
            if let Some(rest) = low.strip_prefix(pfx)
                && !rest.is_empty()
                && rest.chars().all(|c| c.is_ascii_digit())
                && let Some(n) = in_range(rest)
            {
                return Some(n);
            }
        }
    }
    None
}

// Edition / release qualifiers that annotate a cut but are not part of the
// film's TMDB title ("Ultimate Edition", "Director's Cut"). Peeled only when
// TRAILING (see `is_trailing_junk`) so an interior word is never removed.
const EDITION_WORDS: &[&str] = &[
    "ultimate",
    "extended",
    "theatrical",
    "director",
    "directors",
    "special",
    "collector",
    "collectors",
    "anniversary",
    "final",
    "unrated",
    "remastered",
    "limited",
    "deluxe",
    "steelbook",
    "edition",
    "cut",
    "version",
];

/// Region / market codes that retail volume labels append.
const REGION_WORDS: &[&str] = &["uk", "usa", "us", "eu", "na", "ww", "aus", "region"];

/// Disc-format words. `clean_title` already strips multi-word variants
/// ("4k ultra hd", "blu ray"); these single tokens are what a trailing-token
/// peel sees ("BD", "UHD", "3D"-style tokens are caught by the alnum rule).
const FORMAT_WORDS: &[&str] = &[
    "bd", "bdrom", "uhd", "4k", "hd", "sd", "dvd", "bluray", "video",
];

// Edition and format codes that are junk in an all-caps label too, where any short word looks
// like a code. Capitals only: "se" is a word.
const PACKAGING_CODES: &[&str] = &["ue", "se", "ee", "ce", "edc", "ws", "fs", "ntsc", "pal"];

/// Is `s` (lowercased) composed only of roman-numeral letters? Used only to
/// PREVENT trimming a trailing roman numeral ("Rocky II"): a false positive on
/// a real word like "mix" merely keeps that token, which is always safe.
fn is_roman_numeral(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| matches!(c, 'i' | 'v' | 'x' | 'l' | 'c' | 'd' | 'm'))
}

// Letters that start a packaging code ("UPT1", "HDR10"), beside the format, region and edition
// words; "dvd" is here because it reads as a roman numeral there. Any other word of two letters
// or more is the title's, so an unknown one is reviewed.
const CODE_PREFIXES: &[&str] = &[
    "ac", "cd", "cdrom", "dd", "disc", "disco", "disk", "disque", "dts", "dvd", "dvdrom", "hdr",
    "mpeg", "upb", "upt",
];

// Words that number the parts of one title: part 1 is often filed under the title alone.
const PART_WORDS: &[&str] = &["part", "pt", "vol", "volume", "chapter"];

// Letters that are a packaging code, alone or before a number.
fn is_code_word(word: &str) -> bool {
    is_known_junk(word) || CODE_PREFIXES.contains(&word.to_lowercase().as_str())
}

fn is_part_word(word: &str) -> bool {
    PART_WORDS.contains(&word.to_lowercase().as_str())
}

// Whether digits run onto a title word are its number, by what follows them: nothing,
// punctuation, a packaging code or a disc number. In "4K" and "3D" they belong to a format.
fn ends_number(number: &str, after: &str) -> bool {
    let rest = after.trim_start_matches(char::is_alphabetic);
    let letters = &after[..after.len() - rest.len()];
    letters.is_empty()
        || is_code_word(letters)
        // The first half of "Blu-ray" and "Ultra HD".
        || ["blu", "ultra"].contains(&letters.to_lowercase().as_str())
        || (letters.eq_ignore_ascii_case("d")
            && rest.starts_with(|c: char| c.is_ascii_digit())
            && !number.ends_with('3'))
}

// A title word with its number run on ("PART2", "Vol.2", "STORY3", "PART2DISC1"), as the two,
// and whether the number is certain: in "STORY4K" it is not.
fn joined_number(tok: &str) -> Option<(&str, &str, bool)> {
    let tok = tok.trim_start_matches(|c: char| !c.is_alphanumeric());
    let rest = tok.trim_start_matches(char::is_alphabetic);
    let word = &tok[..tok.len() - rest.len()];
    let digits = rest.trim_start_matches(|c: char| !c.is_alphanumeric());
    let after = digits.trim_start_matches(|c: char| c.is_ascii_digit());
    let number = &digits[..digits.len() - after.len()];
    let certain = is_part_word(word)
        || SEASON_WORDS.contains(&word.to_lowercase().as_str())
        || ends_number(number, after);
    (word.chars().count() >= 2 && !number.is_empty() && !is_code_word(word))
        .then_some((word, number, certain))
}

// Whether a token's leading number may be the title's ("2THESTREETS", "48HRS", "2BD", "2D1"):
// not in a format ("3D", "4KUHD", "1080P"), a unit ("10BIT") or a disc count ("2DISC", "1OF2").
fn starts_with_title_number(tok: &str) -> bool {
    let tok = tok.trim_start_matches(|c: char| !c.is_alphanumeric());
    if !tok.starts_with(|c: char| c.is_ascii_digit()) {
        return false;
    }
    let word = tok.trim_start_matches(|c: char| !c.is_alphabetic());
    let after = word.trim_start_matches(char::is_alphabetic);
    let letters = &word[..word.len() - after.len()];
    let digit_next = after.starts_with(|c: char| c.is_ascii_digit());
    let packaging = match letters.to_lowercase().as_str() {
        "" | "bit" | "ch" | "fps" | "gb" | "hz" => true,
        // "3D2D": both versions.
        "d" if after.eq_ignore_ascii_case("2d") => true,
        "d" | "disc" | "discs" | "disk" | "disks" => !digit_next,
        "of" => digit_next,
        l if l.chars().count() == 1 => true,
        l => l
            .strip_prefix(['d', 'k', 'p', 'i'])
            .is_some_and(is_code_word),
    };
    !packaging
}

// "50TH ANNIVERSARY", "2ND EDITION", or a bare round "75TH": the number is the edition's.
fn is_edition_number(tok: &str, next: Option<&&str>) -> bool {
    let low = tok
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_lowercase();
    let suffix = low.trim_start_matches(|c: char| c.is_ascii_digit());
    let Ok(n) = low[..low.len() - suffix.len()].parse::<u32>() else {
        return false;
    };
    let named = next.is_some_and(|w| {
        let w = w
            .trim_matches(|c: char| !c.is_alphanumeric())
            .to_lowercase();
        matches!(w.as_str(), "anniversary" | "edition")
    });
    match suffix {
        "th" => named || (n >= 10 && n % 5 == 0),
        "st" | "nd" | "rd" => named,
        _ => false,
    }
}

// May this TRAILING token be safely peeled off a disc label? Edition/region/ format words and
// obvious codes — but NEVER a bare number or roman numeral, which are sequel markers ("Alien
// 3", "Rocky II").
fn is_known_junk(tok: &str) -> bool {
    if tok.is_empty() {
        return false;
    }
    // Sequel markers are meaningful — never peel.
    if tok.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    let low = tok.to_lowercase();
    if is_roman_numeral(&low) {
        return false;
    }
    if EDITION_WORDS.contains(&low.replace(APOSTROPHES, "").as_str())
        || REGION_WORDS.contains(&low.as_str())
        || FORMAT_WORDS.contains(&low.as_str())
    {
        return true;
    }
    // Mixed-alphanumeric packaging/format code: BD3, UPT1, G51, D2, 3D, 4K.
    // A title word with its number run on is taken out first (`joined_number`).
    let has_alpha = tok.chars().any(|c| c.is_ascii_alphabetic());
    let has_digit = tok.chars().any(|c| c.is_ascii_digit());
    if has_alpha && has_digit {
        return true;
    }
    // A known code, in capitals (lower case is a word).
    tok.chars().all(|c| c.is_ascii_uppercase()) && PACKAGING_CODES.contains(&low.as_str())
}

// Junk by its look: also any short all-caps abbreviation, which says nothing in a label that is
// all capitals. Variants are peeled BEFORE `clean_title` changes the case.
fn is_trailing_junk(tok: &str) -> bool {
    is_known_junk(tok)
        || (!tok.is_empty()
            && tok.len() <= 4
            && tok.chars().all(|c| c.is_ascii_uppercase())
            && !is_roman_numeral(&tok.to_lowercase()))
}

// Progressively-trimmed TMDB query variants for a disc `label`, most specific first: the cleaned
// label, with its season marker before without; each step then peels one more junk-shaped
// trailing token (`is_trailing_junk`).
fn query_variants(label: &str) -> Vec<String> {
    peeled_variants(label, false)
}

// A token without the punctuation around it: "(3-D)" is "3-D".
fn bare(tok: &str) -> &str {
    tok.trim_matches(|c: char| !c.is_alphanumeric())
}

// [`query_variants`]; `sure`: only those whose peeled tokens are certainly not title words.
fn peeled_variants(label: &str, sure: bool) -> Vec<String> {
    // Peeling stops at this many queries. The last step may add two (a title with its season
    // marker and without), so a label sends at most six.
    const MAX_QUERY_VARIANTS: usize = 5;
    // Same separator/year normalization clean_title applies, but WITHOUT the
    // case folding, so junk detection keeps the label's original casing.
    let base = label.replace(['_', '-'], " ");
    let base = strip_paren_year(&base).0;
    let toks: Vec<&str> = base.split_whitespace().collect();
    // Capitals tell a code from a word only in a label that also has small letters.
    let caps_label = !base.chars().any(char::is_lowercase);
    // "3-D" is two tokens here. Only with its hyphen: "IRON_MAN_3_D" may be part 3.
    let hyphen_3d = label
        .split(|c: char| c == '_' || c.is_whitespace())
        .any(|word| bare(word).eq_ignore_ascii_case("3-d"));
    let is_junk = |at: usize| {
        let (tok, word) = (toks[at], bare(toks[at]));
        let before = toks[..at].concat();
        let inside = before.matches(['(', '[']).count() > before.matches([')', ']']).count();
        // "(US)" tells two shows of one name apart, and "Us?" ends a title: only a guess.
        let guess = (inside || word != tok) && REGION_WORDS.contains(&word.to_lowercase().as_str());
        !(sure && guess)
            && (is_known_junk(word) || (!(sure && caps_label) && is_trailing_junk(tok)))
    };
    let mut variants: Vec<String> = Vec::new();
    let mut end = toks.len();
    loop {
        let joined = toks[..end].join(" ");
        let q = clean_label(&joined, true);
        // Decide from the tokens clean_title kept, not the raw last one it may
        // have already stripped (e.g. "disc 2").
        let kept = q.split_whitespace().count().min(end);
        if !q.is_empty() {
            // "Open Season 2" is a film: ask for the title with its marker before without.
            for variant in [clean_label(&joined, false), q] {
                if !variants.contains(&variant) {
                    variants.push(variant);
                }
            }
        }
        if variants.len() >= MAX_QUERY_VARIANTS || kept == 0 {
            break;
        }
        let last = toks[kept - 1];
        let head = toks[..kept - 1].join(" ");
        // A sequel's number run on: ask with the space TMDB's titles have, and peel no further.
        // Beside a season marker it numbers the show's discs, and is peeled as before.
        let numbered = joined_number(last).filter(|&(word, _, certain)| {
            let part = is_part_word(word);
            // A lone word must be a title ("PART2" is none) with a certain number ("Se7en").
            let split = kept > 1 || (certain && !part);
            split
                && season_from_label(&head).is_none()
                && !(part && season_from_label(&toks[kept..].join(" ")).is_some())
        });
        if let Some((word, number, certain)) = numbered {
            // Without a certain number ("STORY4K") the title before it is only a guess.
            let asked = match certain {
                true => format!("{head} {word} {number}"),
                false => format!("{head} {word}"),
            };
            let spaced = clean_label(&asked, true);
            if (certain || !sure) && !spaced.is_empty() && !variants.contains(&spaced) {
                variants.push(spaced);
            }
            let first_part = number.trim_start_matches('0') == "1" && is_part_word(word);
            if !first_part {
                break;
            }
        }
        let titles_own =
            sure && starts_with_title_number(last) && !is_edition_number(last, toks.get(kept));
        let is_3d = hyphen_3d
            && kept > 2
            && bare(toks[kept - 2]) == "3"
            && bare(last).eq_ignore_ascii_case("d");
        // "DIRECTOR_S_CUT": a volume label has no apostrophe, so the "S" is a token of its own.
        let is_possessive = kept > 2
            && bare(last).eq_ignore_ascii_case("s")
            && EDITION_WORDS
                .contains(&format!("{}s", bare(toks[kept - 2]).to_lowercase()).as_str());
        if kept == 1
            || titles_own
            || !(is_3d || is_possessive || is_junk(kept - 1))
            || variants.len() >= MAX_QUERY_VARIANTS
        {
            break;
        }
        end = kept - if is_3d || is_possessive { 2 } else { 1 };
    }
    variants
}

fn urlencoded(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => (b as char).to_string(),
            b' ' => "+".to_string(),
            _ => format!("%{:02X}", b),
        })
        .collect()
}

// ---- TV episode resolution ------------------------------------------------

/// One episode from a TMDB season listing.
#[derive(Debug, Clone, PartialEq)]
pub struct Episode {
    pub number: u16,
    pub name: String,
    /// Runtime in minutes (0 = unknown), used to sanity-check the order-based
    /// title→episode pairing.
    pub runtime_min: u16,
}

/// The episode a ripped title is assigned to, for `Show S{NN}E{MM}` naming.
#[derive(Debug, Clone, PartialEq)]
pub struct EpisodeAssignment {
    pub episode: u16,
    /// TMDB episode name, or "" when unknown (degraded / low-confidence).
    pub name: String,
}

/// Attach TMDB names to disc-ordered episodes without using TMDB runtime or
/// episode count to select titles or infer where this disc begins.
pub fn numbered_episode_names(
    count: usize,
    episodes: &[Episode],
    start: u16,
) -> Vec<EpisodeAssignment> {
    (0..count)
        .map(|i| {
            let episode = start.saturating_add(u16::try_from(i).unwrap_or(u16::MAX));
            let name = episodes
                .iter()
                .find(|candidate| candidate.number == episode)
                .map(|candidate| candidate.name.clone())
                .unwrap_or_default();
            EpisodeAssignment { episode, name }
        })
        .collect()
}

/// Fetch a TV season's episode list from TMDB (`GET /3/tv/{id}/season/{n}`).
///
/// Uses the same shared timeout-bounded `AGENT`, size-capped JSON read, and
/// no-redirect policy as `fetch_multi`. Returns an empty vec on ANY failure
/// (bad id, no season, network, non-JSON) — the TV auto-naming path degrades to
/// plain sequential numbering rather than blocking.
fn season_episodes_with(tv_id: u64, season: u16, client: &Client) -> Vec<Episode> {
    if client.api_key.is_empty() || tv_id == 0 {
        return Vec::new();
    }
    let url = format!(
        "{}/3/tv/{tv_id}/season/{season}?api_key={}",
        api_base(),
        urlencoded(client.api_key)
    );
    let reply = fetch_url_checked(&url, &format!("TV {tv_id} season {season}"), client);
    shaped(reply, client, |json| json["episodes"].is_array())
        .map(|json| parse_episodes(&json))
        .unwrap_or_default()
}

/// Parse the `episodes` array of a `/tv/{id}/season/{n}` response.
fn parse_episodes(json: &serde_json::Value) -> Vec<Episode> {
    let Some(arr) = json["episodes"].as_array() else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|e| {
            let number = u16::try_from(e["episode_number"].as_u64()?).ok()?;
            Some(Episode {
                number,
                name: e["name"].as_str().unwrap_or("").to_string(),
                runtime_min: e["runtime"]
                    .as_u64()
                    .and_then(|r| u16::try_from(r).ok())
                    .unwrap_or(0),
            })
        })
        .collect()
}

/// Assign ripped titles to episodes for `Show S{NN}E{MM}` naming.
///
/// The i-th selected title (in disc order) maps to episode `start + i`. When a
/// TMDB episode of that number exists AND its runtime is plausibly the same as
/// the ripped title's, its name is attached; otherwise the assignment is still
/// numbered but nameless (degraded). `start` defaults to 1 at the call site.
///
/// Order-based by design: disc title order is broadcast order in practice, and
/// the runtime check flags gross violations without over-fitting. `title_secs`
/// is each selected title's duration in seconds, in disc order.
pub fn map_episodes(
    title_secs: &[f64],
    episodes: &[Episode],
    start: u16,
) -> Vec<EpisodeAssignment> {
    title_secs
        .iter()
        .enumerate()
        .map(|(i, &secs)| {
            let episode = start.saturating_add(u16::try_from(i).unwrap_or(u16::MAX));
            let name = episodes
                .iter()
                .find(|e| e.number == episode)
                .filter(|e| runtime_plausible(secs, e.runtime_min))
                .map(|e| e.name.clone())
                .unwrap_or_default();
            EpisodeAssignment { episode, name }
        })
        .collect()
}

// Is a ripped title's `secs` runtime plausibly the TMDB episode's `ep_min`
// minutes? Unknown episode runtime (0) never rejects. Tolerance is the larger
// of 5 minutes and 25% (ad breaks, PAL speed-up routinely shift runtimes).
fn runtime_plausible(secs: f64, ep_min: u16) -> bool {
    if ep_min == 0 {
        return true;
    }
    let title_min = secs / 60.0;
    let tol = (ep_min as f64 * 0.25).max(5.0);
    (title_min - ep_min as f64).abs() <= tol
}

// A better offset must beat the fallback's fit by this many minutes of average runtime
// distance. TMDB runtimes are whole minutes and crowd-sourced, so less is noise.
const ALIGN_MIN_GAIN_MIN: f64 = 1.0;

/// Choose the starting episode number for a disc by aligning its title runtimes against the
/// TMDB season's episode runtimes (instead of counting an offset), so a disc with any
/// distinctively-timed episode is pinned to its true position regardless of how earlier discs
/// split. Returns `fallback` on any absence of signal (no episodes/runtimes, none known at the
/// fallback, a disc that can't fit, a tie, or no offset clearly better than the fallback).
pub fn align_disc_offset(title_secs: &[f64], episodes: &[Episode], fallback: u16) -> u16 {
    let count = title_secs.len();
    if count == 0 || episodes.is_empty() {
        return fallback;
    }
    let Ok(count) = u16::try_from(count) else {
        return fallback;
    };
    // The disc must fit inside the season's episode numbering.
    let min_ep = episodes.iter().map(|e| e.number).min().unwrap_or(1).max(1);
    let max_ep = episodes.iter().map(|e| e.number).max().unwrap_or(0);
    let Some(last_start) = max_ep.checked_sub(count - 1) else {
        return fallback;
    };
    if last_start < min_ep {
        return fallback;
    }
    let mut runtimes = std::collections::HashMap::with_capacity(episodes.len());
    for episode in episodes {
        #[cfg(test)]
        low_metadata_tests::count_runtime_probe();
        runtimes
            .entry(episode.number)
            .or_insert(episode.runtime_min);
    }
    let runtime_of = |number: u16| {
        #[cfg(test)]
        low_metadata_tests::count_runtime_probe();
        runtimes.get(&number).copied()
    };

    // Every offset with comparable pairs: start, average distance, number of pairs.
    let mut fits: Vec<(u16, f64, u32)> = Vec::new();
    for start in min_ep..=last_start {
        let mut dist = 0.0f64;
        let mut signal = 0u32;
        for (i, &secs) in title_secs.iter().enumerate() {
            // A non-finite duration poisons every offset's average: no signal.
            if !secs.is_finite() || secs <= 0.0 {
                continue;
            }
            if let Some(ep_min) = runtime_of(start + i as u16)
                && ep_min > 0
            {
                dist += (secs / 60.0 - ep_min as f64).abs();
                signal += 1;
            }
        }
        if signal > 0 {
            fits.push((start, dist / f64::from(signal), signal));
        }
    }
    let fallback_avg = fits.iter().find(|fit| fit.0 == fallback).map(|fit| fit.1);
    // The disc fits at the fallback but no runtime is known there: nothing speaks against it.
    if fallback_avg.is_none() && (min_ep..=last_start).contains(&fallback) {
        return fallback;
    }
    // One lucky pair is no alignment: an offset needs more than half the pairs of the best
    // covered one. Of those, require a unique minimum.
    let most = fits.iter().map(|fit| fit.2).max().unwrap_or(0);
    let mut best: Option<(u16, f64)> = None;
    let mut tied = false;
    for &(start, avg, _) in fits.iter().filter(|fit| fit.2 * 2 > most) {
        match best {
            Some((_, least)) if (avg - least).abs() <= 1e-9 => tied = true,
            Some((_, least)) if avg > least => {}
            _ => {
                best = Some((start, avg));
                tied = false;
            }
        }
    }
    match best {
        Some((start, avg))
            if !tied && fallback_avg.is_none_or(|fa| fa - avg >= ALIGN_MIN_GAIN_MIN) =>
        {
            start
        }
        _ => fallback,
    }
}

#[cfg(test)]
#[path = "tmdb_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "year_identity_tests.rs"]
mod year_identity_tests;

#[cfg(test)]
#[path = "low_metadata_tests.rs"]
mod low_metadata_tests;
