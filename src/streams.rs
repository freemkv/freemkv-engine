//! Translate the [`Job`](crate::Job)'s language-based stream policy into the
//! library's PID primitive (`libfreemkv::StreamSelection`) for one scanned
//! title. Pure — no I/O. Language identity is resolved with `isolang` so
//! `-a English`, `-a en`, and `-a eng` all match a stream tagged `eng`.

use crate::job::{StreamChoice, StreamFilter};
use isolang::Language;
use libfreemkv::{PidFilter, StreamSelection};

// "German subtitles, and forced only if in English" is a single coherent
// request a single language list can't express — forced subs answer to what
// the viewer is *watching* in, not what full subs answer to.
/// A subtitle policy whose FORCED-subtitle language set is independent of its
/// normal-subtitle language set.
///
/// The `forced` side is matched against subtitle streams whose `forced` flag is
/// set (libfreemkv decides forcedness, including its PGS forced probe; this
/// only reads the flag); the `normal` side against the rest. The resolved
/// selection is the UNION of the two: neither side can remove what the other
/// kept, and either may be [`StreamFilter::None`]. A plain [`StreamFilter`]
/// converts into the both-sides-the-same case — see [`From`] below.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubtitleFilter {
    /// Applied to subtitle streams that are NOT flagged forced.
    pub normal: StreamFilter,
    /// Applied to subtitle streams that ARE flagged forced.
    pub forced: StreamFilter,
}

impl SubtitleFilter {
    /// Two independent sides: `normal` subtitles from one policy, forced
    /// subtitles from another. The user's "only German subtitles, and forced
    /// only if in English" is `split(Langs(["de"]), Langs(["en"]))`.
    pub fn split(normal: StreamFilter, forced: StreamFilter) -> Self {
        SubtitleFilter { normal, forced }
    }
}

// One filter applied to BOTH sides: forcedness is ignored, matching what a
// caller with only a single subtitle list means (`Langs(["de"])` keeps every
// German subtitle whether or not it is forced). Equal sides are missed as one list.
impl From<StreamFilter> for SubtitleFilter {
    fn from(f: StreamFilter) -> Self {
        SubtitleFilter::split(f.clone(), f)
    }
}

impl StreamChoice {
    /// Translate this choice into the library's PID [`StreamSelection`] for one
    /// scanned title. See [`resolve_stream_selection`].
    pub fn resolve(
        &self,
        title: &libfreemkv::DiscTitle,
    ) -> Result<StreamSelection, StreamSelError> {
        resolve_stream_selection_forced(title, &self.audio, &self.subtitles)
    }

    /// [`resolve`](Self::resolve) for a run nobody is watching: a language no stream of
    /// `title` has is logged, and for audio every track is kept, never none.
    pub(crate) fn resolve_or_keep(
        &self,
        title: &libfreemkv::DiscTitle,
        sink: &dyn crate::Sink,
    ) -> Result<StreamSelection, StreamSelError> {
        let mut selection = self.resolve(title)?;
        for miss in self.unmatched(title) {
            let kept = match miss.class {
                "audio" => {
                    selection.audio = PidFilter::All;
                    "every audio track is kept"
                }
                _ => "none is kept",
            };
            let (class, has) = (miss.class, miss.available.join(", "));
            let asked = match miss.requested.is_empty() {
                true => "no language".to_string(),
                false => miss.requested.join(", "),
            };
            let line = format!("no {class} stream in {asked} (the title has {has}): {kept}");
            sink.log(crate::Level::Warn, &crate::mux::log_safe(&line));
        }
        Ok(selection)
    }

    /// Report the language-filtered classes that matched NO stream on `title`
    /// while the title HAS streams of that class — i.e. the user asked for a
    /// language that isn't present, so an unguarded rip would ship a file
    /// missing that whole track class with no hint why. See [`UnmatchedClass`].
    ///
    /// Empty result = nothing to warn about: every class was `all`/`none`, or
    /// its language filter matched at least one stream, or the title simply has
    /// no streams of that class (nothing could match).
    pub fn unmatched(&self, title: &libfreemkv::DiscTitle) -> Vec<UnmatchedClass> {
        let mut out = Vec::new();
        for (class, sel) in self.classes() {
            let _ = check_class(title, sel, class, &mut out);
        }
        out
    }

    // The filtered classes in report order. A split subtitle policy checks BOTH sides, each
    // against only its own streams (a forced-language miss used to go unreported); one list
    // (both sides equal) ignores forcedness, so it is one check over every subtitle.
    fn classes(&self) -> Vec<(StreamClass, &StreamFilter)> {
        let subs = &self.subtitles;
        if subs.normal == subs.forced {
            return vec![
                (StreamClass::Audio, &self.audio),
                (StreamClass::SubtitleAny, &subs.normal),
            ];
        }
        vec![
            (StreamClass::Audio, &self.audio),
            (StreamClass::Subtitle, &subs.normal),
            (StreamClass::SubtitleForced, &subs.forced),
        ]
    }

    /// The requested language tags no language resolves from, in request order,
    /// deduped: what [`StreamSelError::UnknownLanguage`] would later refuse.
    pub(crate) fn unknown_language_tags(&self) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        for sel in [&self.audio, &self.subtitles.normal, &self.subtitles.forced] {
            if let StreamFilter::Langs(tags) = sel {
                for t in tags {
                    if normalize_lang(t).is_none() && !out.contains(&t.as_str()) {
                        out.push(t);
                    }
                }
            }
        }
        out
    }

    /// The class keys whose language request NOT ONE of `titles` can satisfy —
    /// i.e. the whole rip will ship without that track class, however many
    /// titles it writes.
    ///
    /// Unlike [`unmatched`](StreamChoice::unmatched), which answers for ONE
    /// title, a language present on the second title is not a miss just
    /// because the first lacks it. A class NO selected title carries at all is
    /// not reported: there was never a track to keep, so nothing was lost.
    /// Keys are returned in the fixed order audio, subtitle, subtitle_forced.
    pub fn unmatched_everywhere<'a>(
        &self,
        titles: impl IntoIterator<Item = &'a libfreemkv::DiscTitle>,
    ) -> Vec<&'static str> {
        let classes = self.classes();
        let mut missed = vec![false; classes.len()];
        let mut matched = vec![false; classes.len()];
        let mut scratch = Vec::new();
        for title in titles {
            for (i, (class, sel)) in classes.iter().enumerate() {
                scratch.clear();
                match check_class(title, sel, *class, &mut scratch) {
                    ClassVerdict::Missed => missed[i] = true,
                    ClassVerdict::Matched => matched[i] = true,
                    // Not language-filtered, or the title has no such stream:
                    // neither evidence of a miss nor of a hit.
                    ClassVerdict::Unfiltered | ClassVerdict::Absent => {}
                }
            }
        }
        // Before this existed, `-a jpn` on a disc lacking Japanese audio
        // resolved to zero PIDs per-title, muxing a video-only file at exit 0.
        classes
            .iter()
            .enumerate()
            .filter(|(i, _)| missed[*i] && !matched[*i])
            .map(|(_, (class, _))| class.key())
            .collect()
    }
}

/// What one language filter did against one class of one title.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ClassVerdict {
    /// `all` / `none` — nothing to miss.
    Unfiltered,
    /// The title carries no stream of this class at all.
    Absent,
    /// At least one stream of the class matched the request.
    Matched,
    /// The class is present and NOTHING matched — the loss this reports.
    Missed,
}

/// A language-filtered class (audio or subtitle) where the requested languages
/// matched no stream on a title that DOES carry that class. The front-end turns
/// this into a hard error (a single-title rip) or a warn-and-skip (a batch), so
/// a typo — or a language simply absent from one title — never silently ships a
/// track-less file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnmatchedClass {
    /// Stable class key the front-end localizes: `"audio"`, `"subtitle"` or
    /// `"subtitle_forced"`.
    ///
    /// These are the full set — they are [`StreamClass::key`]'s output, and a
    /// front-end's lookup table must cover all three. `"subtitle_forced"` is
    /// the newest: a forced-subtitle request is filtered independently of the
    /// ordinary subtitle request, so it can go unmatched on its own.
    pub class: &'static str,
    /// The language tags the user requested, verbatim.
    pub requested: Vec<String>,
    /// The languages actually present on the title for this class (sorted,
    /// deduped) — what to show so the user can correct the request.
    pub available: Vec<String>,
}

fn check_class(
    title: &libfreemkv::DiscTitle,
    sel: &StreamFilter,
    class: StreamClass,
    out: &mut Vec<UnmatchedClass>,
) -> ClassVerdict {
    // Only an explicit language filter can "miss"; all/none are always honored.
    let StreamFilter::Langs(tags) = sel else {
        return ClassVerdict::Unfiltered;
    };
    // Keep EVERY stream, including empty-language-tag ones: "no audio" is not a
    // miss, but "audio with no language tag" is (a filter can't match it).
    // Filtering empties out made the two identical, shipping video-only at exit 0.
    let present: Vec<String> = class_languages(title, class);
    if present.is_empty() {
        // The title has no streams of this class at all — nothing to match, and
        // not a "wrong file": there was never a track to keep.
        return ClassVerdict::Absent;
    }
    let wanted: Vec<Language> = tags.iter().filter_map(|t| normalize_lang(t)).collect();
    let any_match = present
        .iter()
        .any(|l| stream_lang(l).is_some_and(|pl| wanted.iter().any(|&w| same_language(pl, w))));
    if !any_match {
        // Report an untagged track as "und" (ISO 639-2 undetermined), not a
        // blank, so the message reads "available audio: und" instead of
        // trailing off, showing the tracks exist but carry no language.
        let mut available: Vec<String> = present
            .into_iter()
            .map(|l| if l.is_empty() { "und".to_string() } else { l })
            .collect();
        available.sort();
        available.dedup();
        out.push(UnmatchedClass {
            class: class.key(),
            requested: tags.clone(),
            available,
        });
        return ClassVerdict::Missed;
    }
    ClassVerdict::Matched
}

// Raw language tags of every stream of `class` on `title` (order preserved,
// not deduped). Empty tags are RETAINED: an untagged stream still counts as a
// stream of the class, so "no tracks" stays distinguishable from "no tagged".
fn class_languages(title: &libfreemkv::DiscTitle, class: StreamClass) -> Vec<String> {
    match class {
        StreamClass::Audio => title
            .audio_streams()
            .map(|a| a.language.to_string())
            .collect(),
        StreamClass::Subtitle => title
            .subtitle_streams()
            .filter(|s| !s.forced)
            .map(|s| s.language.to_string())
            .collect(),
        StreamClass::SubtitleForced => title
            .subtitle_streams()
            .filter(|s| s.forced)
            .map(|s| s.language.to_string())
            .collect(),
        StreamClass::SubtitleAny => title
            .subtitle_streams()
            .map(|s| s.language.to_string())
            .collect(),
    }
}

/// What can go wrong translating a language policy. `Sink`-renderable data, not
/// prose — the front-end localizes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamSelError {
    /// A requested tag resolves to no known language — a typo (`"Klingonish"`),
    /// not a disc property. Hard error.
    UnknownLanguage { tag: String },
    /// An index outside the complete audio or subtitle list.
    IndexOutOfRange {
        class: &'static str,
        requested: usize,
        count: usize,
    },
}

/// The coded form, for callers that surface a selection error as an I/O error: E9083 for an
/// unknown language, E9087 for an index out of range.
impl From<StreamSelError> for libfreemkv::Error {
    fn from(e: StreamSelError) -> Self {
        match e {
            StreamSelError::IndexOutOfRange {
                class,
                requested,
                count,
            } => libfreemkv::Error::StreamIndexOutOfRange {
                class: class.into(),
                requested,
                count,
            },
            StreamSelError::UnknownLanguage { tag } => {
                libfreemkv::Error::StreamLanguageUnknown { tag }
            }
        }
    }
}

/// Translate the audio + subtitle policy for ONE scanned title into a lib
/// `StreamSelection` (PIDs). A `Langs` tag that resolves to no known language
/// is an [`StreamSelError::UnknownLanguage`]. A resolvable tag that simply has
/// no matching stream on THIS title yields no PIDs for it here — the caller
/// (preflight) decides whether that is a disc-wide error or a per-title skip.
pub fn resolve_stream_selection(
    title: &libfreemkv::DiscTitle,
    audio: &StreamFilter,
    subtitles: &StreamFilter,
) -> Result<StreamSelection, StreamSelError> {
    resolve_stream_selection_forced(title, audio, &subtitles.clone().into())
}

/// As [`resolve_stream_selection`], but the subtitle policy carries an
/// independent forced-subtitle language set ([`SubtitleFilter`]). The subtitle
/// PIDs are the UNION of (non-forced streams matching `subtitles.normal`) and
/// (forced streams matching `subtitles.forced`), in stream order.
///
/// `resolve_stream_selection` is this function with the same filter on both
/// sides, so there is one matcher, not two.
pub fn resolve_stream_selection_forced(
    title: &libfreemkv::DiscTitle,
    audio: &StreamFilter,
    subtitles: &SubtitleFilter,
) -> Result<StreamSelection, StreamSelError> {
    Ok(StreamSelection {
        audio: resolve_audio(title, audio)?,
        subtitle: resolve_subtitles(title, subtitles)?,
    })
}

#[derive(Clone, Copy)]
enum StreamClass {
    Audio,
    Subtitle,
    /// Forced subtitles, checked SEPARATELY from full ones. The two are chosen
    /// independently ("German subtitles, forced only if English"), so a request
    /// that matches nothing on one side says nothing about the other.
    SubtitleForced,
    /// Every subtitle, forced or not: one list that ignores forcedness.
    SubtitleAny,
}

impl StreamClass {
    /// Stable, localizable key for this class.
    fn key(self) -> &'static str {
        match self {
            StreamClass::Audio => "audio",
            StreamClass::Subtitle | StreamClass::SubtitleAny => "subtitle",
            StreamClass::SubtitleForced => "subtitle_forced",
        }
    }
}

// A StreamFilter with its language tags already resolved to identities: every
// tag is validated ONCE, before any stream is looked at, so a typo is reported
// as UnknownLanguage whether or not the disc has a stream that would match.
enum Wanted {
    All,
    None,
    Langs(Vec<Language>),
    Indices(Vec<usize>),
}

pub(crate) struct AudioPreference(Vec<Language>);

impl AudioPreference {
    pub(crate) fn new(audio: &StreamFilter) -> Self {
        let mut wanted: Vec<Language> = Vec::new();
        if let StreamFilter::Langs(tags) = audio {
            for tag in tags {
                match normalize_lang(tag) {
                    Some(language) if wanted.contains(&language) => {}
                    Some(language) => wanted.push(language),
                    None => {
                        tracing::warn!(tag = ?tag, "no such language; ignored when picking a title")
                    }
                }
            }
        }
        Self(wanted)
    }

    // No language wanted: every title scores 0, so its tags need no resolving.
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    // Count requested languages, not tracks: duplicate tracks add no coverage. More exact tags rank
    // first, then more covered. `languages` are resolved once per title.
    pub(crate) fn score_languages(&self, languages: &[Option<Language>]) -> usize {
        let count = |matches: &dyn Fn(Language, Language) -> bool| {
            self.0
                .iter()
                .filter(|&&wanted| languages.iter().flatten().any(|&l| matches(l, wanted)))
                .count()
        };
        count(&|a, b| a == b) * (self.0.len() + 1) + count(&same_language)
    }
}

impl Wanted {
    fn compile(sel: &StreamFilter) -> Result<Wanted, StreamSelError> {
        Ok(match sel {
            StreamFilter::All => Wanted::All,
            StreamFilter::None => Wanted::None,
            StreamFilter::Indices(indices) => Wanted::Indices(indices.clone()),
            StreamFilter::Langs(tags) => Wanted::Langs(
                tags.iter()
                    .map(|t| {
                        normalize_lang(t)
                            .ok_or_else(|| StreamSelError::UnknownLanguage { tag: t.clone() })
                    })
                    .collect::<Result<_, _>>()?,
            ),
        })
    }

    // Narrow a language list to what `tags` carry: each wanted language as tagged, else its
    // general language or a specific one of it.
    fn among<'a>(self, tags: impl Iterator<Item = &'a str>) -> Wanted {
        match self {
            Wanted::Langs(wanted) => {
                let present: Vec<Language> = tags.filter_map(stream_lang).collect();
                let mut kept = Vec::new();
                for language in wanted {
                    if present.contains(&language) {
                        kept.push(language);
                    } else {
                        kept.extend(
                            (present.iter().copied()).filter(|&l| same_language(l, language)),
                        );
                    }
                }
                Wanted::Langs(kept)
            }
            other => other,
        }
    }

    /// Does this side keep a stream tagged `lang`? An untagged stream is `und`; an
    /// unresolvable tag matches no language, so only `All` or the stream's index keeps it.
    fn keeps(&self, lang: &str, index: usize) -> bool {
        match self {
            Wanted::All => true,
            Wanted::None => false,
            Wanted::Indices(indices) => indices.contains(&index),
            Wanted::Langs(langs) => stream_lang(lang).is_some_and(|l| langs.contains(&l)),
        }
    }
}

fn resolve_audio(
    title: &libfreemkv::DiscTitle,
    sel: &StreamFilter,
) -> Result<PidFilter, StreamSelError> {
    // `All` stays the library's `All` rather than an enumerated PID list, so an
    // unfiltered rip is byte-identical to no selection at all.
    if matches!(sel, StreamFilter::All) {
        return Ok(PidFilter::All);
    }
    validate_indices(sel, "audio", title.audio_streams().count())?;
    let wanted = Wanted::compile(sel)?.among(title.audio_streams().map(|a| a.language.as_str()));
    // A SET, not a fallback chain: every audio stream matching ANY listed
    // language is kept, so "German & Spanish audio" keeps both.
    Ok(PidFilter::Only(
        title
            .audio_streams()
            .enumerate()
            .filter(|(i, a)| wanted.keeps(&a.language, i + 1))
            .map(|(_, a)| a.pid)
            .collect(),
    ))
}

// Subtitle PIDs = (non-forced streams matching sel.normal) ∪ (forced streams
// matching sel.forced). Each stream is classified by the `forced` flag
// libfreemkv already set (never re-derived), so the two sides never contend.
fn resolve_subtitles(
    title: &libfreemkv::DiscTitle,
    sel: &SubtitleFilter,
) -> Result<PidFilter, StreamSelError> {
    // Both sides unfiltered is the archival default: keep the library's `All`.
    if matches!(sel.normal, StreamFilter::All) && matches!(sel.forced, StreamFilter::All) {
        return Ok(PidFilter::All);
    }
    // Compile both sides up front: a typo on the forced side is an error even
    // when the disc carries no forced subtitle at all.
    let count = title.subtitle_streams().count();
    validate_indices(&sel.normal, "subtitle", count)?;
    validate_indices(&sel.forced, "subtitle", count)?;
    // One list for both sides ignores forcedness, so it is matched against every subtitle.
    let one_list = sel.normal == sel.forced;
    let side = |forced: bool| {
        title
            .subtitle_streams()
            .filter(move |s| one_list || s.forced == forced)
            .map(|s| s.language.as_str())
    };
    let normal = Wanted::compile(&sel.normal)?.among(side(false));
    let forced = Wanted::compile(&sel.forced)?.among(side(true));
    Ok(PidFilter::Only(
        title
            .subtitle_streams()
            .enumerate()
            .filter(|(i, s)| {
                if s.forced {
                    forced.keeps(&s.language, i + 1)
                } else {
                    normal.keeps(&s.language, i + 1)
                }
            })
            .map(|(_, s)| s.pid)
            .collect(),
    ))
}

// A stream's language: an untagged one is `und` (undetermined), as the refusal reports it.
pub(crate) fn stream_lang(tag: &str) -> Option<Language> {
    #[cfg(test)]
    LANG_LOOKUPS.with(|n| n.set(n.get() + 1));
    match tag.trim().is_empty() {
        true => Some(Language::Und),
        false => normalize_lang(tag),
    }
}

// The general language of one that has a code of its own: the pairs libfreemkv's default-track
// choice knows (labels `SPECIFIC_LANGUAGES`).
fn general_language(language: Language) -> Option<&'static str> {
    match language.to_639_3() {
        "cmn" | "yue" => Some("zho"),
        "nob" | "nno" => Some("nor"),
        _ => None,
    }
}

// The same language, or a specific one and its general one; never two specific ones.
fn same_language(a: Language, b: Language) -> bool {
    a == b || general_language(a) == Some(b.to_639_3()) || general_language(b) == Some(a.to_639_3())
}

// Stream tags resolved on this thread, so a test can see which paths resolve none.
#[cfg(test)]
thread_local! {
    pub(crate) static LANG_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static NAMES_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Whether selection understands `tag` as a language: an ISO 639 code, a BCP-47 or POSIX
/// locale ("pt-BR", "en_US.UTF-8"), a withdrawn DVD-era code ("iw") or an English name. Front
/// ends check a presentation language with this before accepting it, since title selection never
/// reports one it cannot match. [`canonical_language_code`] gives the code of an accepted tag,
/// except `und` (undetermined), which is accepted and has none.
pub fn is_language_tag(tag: &str) -> bool {
    normalize_lang(tag).is_some()
}

/// Resolve `tag` (an ISO 639 code, BCP-47 or POSIX locale, withdrawn DVD-era code, or English
/// name) to its canonical 3-letter ISO 639-3 / 639-2/T code. Returns `None` for empty,
/// unrecognized, or undetermined (`"und"`) tags.
pub fn canonical_language_code(tag: &str) -> Option<String> {
    normalize_lang(tag)
        .filter(|&l| l != Language::Und)
        .map(|l| l.to_639_3().to_string())
}

// Whether a main audio track of `title` that `kept` holds is in `asked`, or tagged just so (a
// private code): the tracks the library picks an asked default from.
pub(crate) fn has_main_audio_in(
    title: &libfreemkv::DiscTitle,
    kept: &PidFilter,
    asked: &str,
) -> bool {
    let want = normalize_lang(asked);
    title
        .audio_streams()
        .filter(|a| !a.secondary && a.purpose == libfreemkv::LabelPurpose::Normal)
        .filter(|a| !matches!(kept, PidFilter::Only(pids) if !pids.contains(&a.pid)))
        .any(|a| {
            a.language
                .as_str()
                .trim()
                .eq_ignore_ascii_case(asked.trim())
                || want
                    .zip(stream_lang(a.language.as_str()))
                    .is_some_and(|(w, l)| same_language(w, l))
        })
}

// Canonicalize an optional language tag for libfreemkv, preserving non-empty unrecognized
// codes as passthrough while dropping empty or undetermined (`"und"`) tags.
pub(crate) fn canonical_or_raw(tag: Option<&str>) -> Option<String> {
    let trimmed = tag?.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(lang) = normalize_lang(trimmed) {
        return (lang != Language::Und).then(|| lang.to_639_3().to_string());
    }
    Some(trimmed.to_string())
}

/// Normalize a language tag to a language identity, case-insensitively: a 639-1, 639-2/T,
/// 639-2/B, 639-3 or withdrawn DVD-era code, an English name, or a BCP-47 or POSIX locale of
/// such a code. `None` if unrecognized. The whole tag is looked up first: a name can start with
/// another language's code ("Aka-Bea" is not Akan).
pub(crate) fn normalize_lang(tag: &str) -> Option<Language> {
    let lower = tag.trim().to_lowercase();
    if lower.is_empty() {
        return None;
    }
    code_lang(&lower)
        .or_else(|| everyday_name(&lower).and_then(Language::from_639_3))
        .or_else(|| isolang_name(&lower))
        .or_else(|| {
            // A POSIX locale's encoding and modifier ("en_US.UTF-8", "sr_RS@latin") say nothing
            // about the language.
            let locale = lower.split(['.', '@']).next()?;
            match locale.split_once(['-', '_']) {
                Some((base, rest)) => code_lang(base)
                    .filter(|&language| is_locale_suffix(language, rest))
                    .map(|language| extended_language(language, rest).unwrap_or(language)),
                // No territory: "eo.UTF-8", "sr@latin".
                None => code_lang(locale),
            }
        })
}

// The first language isolang calls `name` (lowercase). Its own lookup folds ASCII letters only.
fn isolang_name(name: &str) -> Option<Language> {
    static BY_NAME: std::sync::LazyLock<std::collections::HashMap<String, Language>> =
        std::sync::LazyLock::new(|| {
            let mut names = std::collections::HashMap::new();
            for language in Language::match_names(|_| true) {
                #[cfg(test)]
                NAMES_READ.with(|n| n.set(n.get() + 1));
                let name = language.to_name().to_lowercase();
                names.entry(name).or_insert(language);
            }
            names
        });
    BY_NAME.get(name).copied()
}

// A lowercase code's language: 639-1 two-letter (withdrawn codes that discs carry through their
// current one), then 639-3/639-2-T three-letter, then 639-2/B bibliographic (fre, ger, dut, …)
// through its /T form.
fn code_lang(code: &str) -> Option<Language> {
    let current = match code {
        "iw" => "he",
        "in" => "id",
        "ji" => "yi",
        "jw" => "jv",
        "mo" | "mol" => "ro",
        "scc" => "sr",
        "scr" => "hr",
        other => other,
    };
    Language::from_639_1(current)
        .or_else(|| Language::from_639_3(code))
        .or_else(|| bib_to_terminologic(code).and_then(Language::from_639_3))
}

// The registered variants of letters only (IANA language subtag registry). A list, because by
// shape they are any word of 5 to 8 letters, so a rule would take a mistyped language
// ("en-frnch") for one. A variant with a digit needs no entry.
const LETTER_VARIANTS: &[&str] = &[
    "akhmimic", "akuapem", "aluku", "anpezo", "aranes", "arevela", "arevmda", "arkaika", "asante",
    "auvern", "balanka", "barese", "barla", "basiceng", "bauddha", "bciav", "bcizbl", "biscayan",
    "biske", "blasl", "bohairic", "bohoric", "boont", "bornholm", "cisaup", "cornu", "creiss",
    "dajnko", "ekavsk", "emodeng", "fascia", "fayyumic", "fodom", "fonipa", "fonkirsh", "fonnapa",
    "fonupa", "fonxsamp", "gallo", "gascon", "gherd", "grclass", "grital", "grmistr", "hanoi",
    "hepburn", "heploc", "hognorsk", "hsistemo", "huett", "ijekavsk", "itihasa", "ivanchov",
    "jauer", "jyutping", "kkcor", "kleinsch", "kociewie", "kscor", "laukika", "leidentr",
    "lemosin", "lengadoc", "lipaw", "lycopol", "mdcegyp", "mdctrans", "mesokem", "metelko",
    "moderat", "monoton", "ndyuka", "nedis", "newfound", "nicard", "njiva", "nulik", "oecher",
    "osojs", "oxendict", "pamaka", "peano", "pehoeji", "pinyin", "polyton", "provenc", "puter",
    "radikalt", "rigik", "rozaj", "rumgr", "sahidic", "saigon", "scotland", "scouse", "simple",
    "slepe", "solba", "sotav", "spanglis", "stadi", "surmiran", "sursilv", "sutsilv", "synnejyl",
    "taglish", "tailo", "tarask", "tongyong", "tunumiit", "uccor", "ucrcor", "ulster", "unifon",
    "vaidika", "valbadia", "valencia", "vallader", "vecdruka", "viennese", "vivaraup", "wadegile",
    "xsistemo",
];

// The languages whose tag an extended language subtag may follow ("zh-yue"), as ISO 639-3.
const EXTLANG_PREFIXES: [&str; 7] = ["ara", "kok", "lav", "msa", "swa", "uzb", "zho"];

// The specific language an extended subtag names ("zh-yue" is Cantonese, RFC 5646 §4.5), when
// a track of the general one still matches it. Any other ("ar-arz") stays the general language.
fn extended_language(language: Language, rest: &str) -> Option<Language> {
    let subtag = rest.split(['-', '_']).next()?;
    Language::from_639_3(subtag)
        .filter(|&specific| general_language(specific) == Some(language.to_639_3()))
}

// Whether `rest` is what RFC 5646 §2.1 lets follow `language`: an extended language, a script,
// a region, variants, then an extension or private use part after a one-character subtag.
fn is_locale_suffix(language: Language, rest: &str) -> bool {
    let subtags: Vec<&str> = rest.split(['-', '_']).collect();
    let well_formed =
        |s: &&str| (1..=8).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric());
    if !subtags.iter().all(well_formed) {
        return false;
    }
    let extension = subtags.iter().position(|s| s.len() == 1);
    if extension == Some(subtags.len() - 1) {
        return false;
    }
    let letters = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_alphabetic());
    let has_digit = |s: &str| s.bytes().any(|b| b.is_ascii_digit());
    let mut subtags = subtags[..extension.unwrap_or(subtags.len())]
        .iter()
        .copied()
        .peekable();
    if EXTLANG_PREFIXES.contains(&language.to_639_3()) {
        subtags.next_if(|s| letters(s, 3));
    }
    let script = subtags.next_if(|s| letters(s, 4)).is_some();
    let region = subtags
        .next_if(|s| letters(s, 2) || (s.len() == 3 && s.bytes().all(|b| b.is_ascii_digit())));
    let mut anchored = script || region.is_some();
    subtags.all(|s| {
        anchored |= has_digit(s) || LETTER_VARIANTS.contains(&s);
        anchored && (s.len() >= 5 || (s.len() == 4 && s.starts_with(|c: char| c.is_ascii_digit())))
    })
}

/// The ISO 639-2/B (bibliographic) codes that differ from 639-2/T (=639-3),
/// mapped to their /T form so `isolang::from_639_3` can resolve them.
fn bib_to_terminologic(code: &str) -> Option<&'static str> {
    Some(match code {
        "alb" => "sqi",
        "arm" => "hye",
        "baq" => "eus",
        "bur" => "mya",
        "cze" => "ces",
        "chi" => "zho",
        "dut" => "nld",
        "fre" => "fra",
        "geo" => "kat",
        "ger" => "deu",
        "gre" => "ell",
        "ice" => "isl",
        "mac" => "mkd",
        "mao" => "mri",
        "may" => "msa",
        "per" => "fas",
        "rum" => "ron",
        "slo" => "slk",
        "tib" => "bod",
        "wel" => "cym",
        _ => return None,
    })
}

// English names isolang lacks, as it knows one per language: the other plain names of the ISO
// 639-2 list (no comma, bracket or group of languages), and usual ones ("Greek", "Farsi"). Also
// names it gives first to a language with no ISO 639-2 code ("Konkani" is `kok`, not `knn`).
fn everyday_name(name: &str) -> Option<&'static str> {
    Some(match name {
        "greek" => "ell",
        "farsi" => "fas",
        "mandarin" => "cmn",
        "cantonese" => "yue",
        "flemish" => "nld",
        "castilian" => "spa",
        "valencian" => "cat",
        "moldavian" | "moldovan" => "ron",
        "bokmål" | "bokmal" | "norwegian bokmal" => "nob",
        "nynorsk" => "nno",
        "punjabi" => "pan",
        "pashto" => "pus",
        "sinhalese" => "sin",
        "kyrgyz" => "kir",
        "uyghur" => "uig",
        "haitian creole" => "hat",
        "ainu" => "ain",
        "dogri" => "doi",
        "fang" => "fan",
        "konkani" => "kok",
        "marwari" => "mwr",
        "adygei" => "ady",
        "mapuche" => "arn",
        "asturleonese" | "bable" | "leonese" => "ast",
        "bedawiyet" => "bej",
        "edo" => "bin",
        "blin" => "byn",
        "dene suline" => "chp",
        "church slavonic" | "old bulgarian" | "old church slavonic" | "old slavonic" => "chu",
        "crimean turkish" => "crh",
        "tlicho" => "dgr",
        "divehi" | "maldivian" => "div",
        "pilipino" => "fil",
        "gaelic" => "gla",
        "alemannic" | "alsatian" => "gsw",
        "gwich'in" => "gwi",
        "mong" => "hmn",
        "nuosu" => "iii",
        "occidental" => "ile",
        "jingpho" => "kac",
        "greenlandic" => "kal",
        "central khmer" => "khm",
        "sakan" => "kho",
        "gikuyu" => "kik",
        "kwanyama" => "kua",
        "limburger" | "limburgish" => "lim",
        "letzeburgesch" => "ltz",
        "micmac" => "mic",
        "navaho" => "nav",
        "low saxon" => "nds",
        "nepal bhasa" | "newar" => "new",
        "northern sotho" | "sepedi" => "nso",
        "classical nepal bhasa" | "old newari" => "nwc",
        "chewa" | "chichewa" => "nya",
        "ossetic" => "oss",
        "kapampangan" => "pam",
        "cook islands maori" => "rar",
        "aromanian" | "arumanian" => "rup",
        "tlhingan-hol" => "tlh",
        "wolaitta" => "wal",
        "oirat" => "xal",
        "bliss" | "blissymbolics" => "zbl",
        "chuang" => "zha",
        "dimili" | "dimli" | "kirdki" | "kirmanjki" | "zazaki" => "zza",
        _ => return None,
    })
}

fn validate_indices(
    sel: &StreamFilter,
    class: &'static str,
    count: usize,
) -> Result<(), StreamSelError> {
    if let StreamFilter::Indices(indices) = sel {
        for &requested in indices {
            if requested == 0 || requested > count {
                return Err(StreamSelError::IndexOutOfRange {
                    class,
                    requested,
                    count,
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "streams_tests.rs"]
mod tests;
