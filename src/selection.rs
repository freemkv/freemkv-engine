//! Selection view of scanned titles shared by scan/UI, planners, and execution.

use crate::presentation::PresentationIdentity;
use crate::{Selection, StreamFilter};
use libfreemkv::DiscTitle;
use libfreemkv::disc::{EpisodeEvidence, Extent, TitleSelectionEvidence};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

#[path = "selection_suggest.rs"]
mod suggest;
pub use suggest::{Alternate, Suggestion};

/// Lightweight title data, borrowed from the scanned titles (owned after
/// [`SelectionModel::into_owned`]); indices refer to the original canonical scan order.
#[derive(Debug, Clone, PartialEq)]
struct SelectionTitle<'a> {
    index: usize,
    playlist_id: u16,
    duration_secs: f64,
    presentation: Option<PresentationIdentity<'a>>,
    // Raw tags: resolved only when a language preference scores them.
    audio_tags: Vec<Cow<'a, str>>,
    evidence: Cow<'a, TitleSelectionEvidence>,
    // DVD titles are compared and ordered by sector extents, others by segments.
    dvd: bool,
    // Sector extents in play order; empty ones are skipped where they are read.
    extents: Cow<'a, [Extent]>,
    video: Option<VideoSignature>,
    // Raw tag of the first non-secondary audio stream, resolved only when suggesting.
    primary_audio: Option<Cow<'a, str>>,
}

impl SelectionTitle<'_> {
    // Sector ranges `[start, end)` of the non-empty extents, in play order.
    fn sector_ranges(&self) -> impl Iterator<Item = (u64, u64)> {
        (self.extents.iter())
            .filter(|extent| extent.sector_count > 0)
            .map(|extent| {
                let start = u64::from(extent.start_lba);
                (start, start + u64::from(extent.sector_count))
            })
    }

    fn into_owned(self) -> SelectionTitle<'static> {
        fn owned(tag: Cow<'_, str>) -> Cow<'static, str> {
            Cow::Owned(tag.into_owned())
        }
        SelectionTitle {
            index: self.index,
            playlist_id: self.playlist_id,
            duration_secs: self.duration_secs,
            presentation: self.presentation.map(PresentationIdentity::into_owned),
            audio_tags: self.audio_tags.into_iter().map(owned).collect(),
            evidence: Cow::Owned(self.evidence.into_owned()),
            dvd: self.dvd,
            extents: Cow::Owned(self.extents.into_owned()),
            video: self.video,
            primary_audio: self.primary_audio.map(owned),
        }
    }
}

/// The primary video stream's shape, one half of an episode set's signature.
#[derive(Debug, Clone, Copy, PartialEq)]
struct VideoSignature {
    codec: libfreemkv::Codec,
    resolution: libfreemkv::Resolution,
    frame_rate: libfreemkv::FrameRate,
}

/// How an episode-intended pick resolves. `Run` may proceed; `Confirm` holds for the
/// operator, who confirms `suggested` (empty when none or several `clusters` qualify).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolved {
    Run {
        titles: Vec<usize>,
        episodes: bool,
    },
    Confirm {
        suggested: Vec<usize>,
        clusters: Vec<Vec<usize>>,
        alternates: Vec<Alternate>,
        reason: SelectionReviewReason,
    },
}

/// The selection view of a disc's titles. It borrows them, so building one per call
/// copies no title data; [`SelectionModel::into_owned`] detaches one a front end keeps.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SelectionModel<'a> {
    titles: Vec<SelectionTitle<'a>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionReviewReason {
    MissingEpisodeRoster,
    IncompleteEpisodeRoster,
    ConflictingEpisodeRoster,
    InvalidEpisodeRoster,
}

impl SelectionReviewReason {
    pub fn key(self) -> &'static str {
        match self {
            Self::MissingEpisodeRoster => "missing-episode-roster",
            Self::IncompleteEpisodeRoster => "incomplete-episode-roster",
            Self::ConflictingEpisodeRoster => "conflicting-episode-roster",
            Self::InvalidEpisodeRoster => "invalid-episode-roster",
        }
    }
}

/// A selection the evidence does not prove. `candidates` may size a key scope or a damage
/// measurement; they never authorize a rip. As an error it is E9086
/// (`SelectionReviewRequired`), carrying [`SelectionReviewReason::key`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectionReview {
    pub reason: SelectionReviewReason,
    pub candidates: Vec<usize>,
}

impl From<SelectionReview> for libfreemkv::Error {
    fn from(review: SelectionReview) -> Self {
        libfreemkv::Error::SelectionReviewRequired {
            reason: review.reason.key(),
        }
    }
}

impl<'a> SelectionModel<'a> {
    /// The model of `titles`, borrowing them.
    pub fn from_titles(titles: &'a [DiscTitle]) -> Self {
        Self {
            titles: titles
                .iter()
                .enumerate()
                .map(|(index, title)| SelectionTitle {
                    index,
                    playlist_id: title.playlist_id,
                    duration_secs: title.duration_secs,
                    presentation: crate::presentation::identity(title),
                    audio_tags: title
                        .audio_streams()
                        .filter(|a| !title.selection_evidence.unlisted.contains(&a.pid))
                        .map(|audio| Cow::Borrowed(audio.language.as_str()))
                        .collect(),
                    evidence: Cow::Borrowed(&title.selection_evidence),
                    dvd: title.content_format == libfreemkv::ContentFormat::DvdPs,
                    extents: Cow::Borrowed(&title.extents),
                    video: (title.video_streams())
                        .find(|video| !video.secondary)
                        .map(|video| VideoSignature {
                            codec: video.codec,
                            resolution: video.resolution,
                            frame_rate: video.frame_rate,
                        }),
                    primary_audio: (title.audio_streams())
                        .find(|audio| !audio.secondary)
                        .map(|audio| Cow::Borrowed(audio.language.as_str())),
                })
                .collect(),
        }
    }

    /// This model holding its own copy of the title data, free of the titles it was built
    /// from: for a front end that keeps the model beside (or after) the scan.
    pub fn into_owned(self) -> SelectionModel<'static> {
        SelectionModel {
            titles: self
                .titles
                .into_iter()
                .map(SelectionTitle::into_owned)
                .collect(),
        }
    }

    /// The executable titles `selection` names, or the review it needs. `audio` (or an
    /// explicit `presentation` language, which outranks it) picks among equivalent cuts.
    /// Only `Episodes` can need review; an empty disc's `MainMovie` is no titles.
    pub fn select(
        &self,
        selection: &Selection,
        audio: &StreamFilter,
        presentation: Option<&str>,
    ) -> Result<Vec<usize>, SelectionReview> {
        Ok(match selection {
            Selection::Episodes => match self.episode_roster() {
                Ok(members) => self.representatives(members, &self.scores(audio, presentation)),
                Err(reason) => {
                    return Err(SelectionReview {
                        reason,
                        candidates: self.representatives(
                            (0..self.titles.len()).collect(),
                            &self.scores(audio, presentation),
                        ),
                    });
                }
            },
            Selection::MainMovie => self.main_title(audio, presentation).into_iter().collect(),
            Selection::All => (0..self.titles.len()).collect(),
            Selection::Titles(indices) => {
                let mut seen = HashSet::new();
                indices
                    .iter()
                    .copied()
                    .filter(|&index| index < self.titles.len() && seen.insert(index))
                    .collect()
            }
            Selection::Longest => self
                .titles
                .iter()
                .filter(|title| title.duration_secs.is_finite())
                .fold(None::<&SelectionTitle>, |best, title| match best {
                    Some(previous) if title.duration_secs <= previous.duration_secs => best,
                    _ => Some(title),
                })
                .map(|title| vec![title.index])
                .unwrap_or_default(),
        })
    }

    /// Prefer proven authored episodes; without episode evidence use the main film.
    /// Partial or contradictory evidence still requires review.
    pub fn main_or_episodes(
        &self,
        audio: &StreamFilter,
        presentation: Option<&str>,
    ) -> Result<Vec<usize>, SelectionReview> {
        match self.select(&Selection::Episodes, audio, presentation) {
            Err(review) if review.reason == SelectionReviewReason::MissingEpisodeRoster => {
                self.select(&Selection::MainMovie, audio, presentation)
            }
            answer => answer,
        }
    }

    /// The main title, which never needs review: title 0 unless another cut of it carries
    /// more of the wanted languages (as [`select`](Self::select)). `None`: no titles.
    pub fn main_title(&self, audio: &StreamFilter, presentation: Option<&str>) -> Option<usize> {
        let main = self.titles.first()?;
        let mut best = 0;
        // Languages only matter against a described title 0 with something to compare to.
        if let Some(identity) = &main.presentation
            && self.titles.len() > 1
        {
            let scores = self.scores(audio, presentation);
            for (index, title) in self.titles.iter().enumerate().skip(1) {
                if scores[index] > scores[best]
                    && title
                        .presentation
                        .as_ref()
                        .is_some_and(|other| other.branch_variant(identity))
                {
                    best = index;
                }
            }
        }
        Some(best)
    }

    /// Server/desktop entry point for an episode-intended pick. A proven roster of 2+ runs as
    /// episodes; one that collapses to fewer runs the main title; a disc of one title runs it.
    /// Without a proven roster the operator confirms a [`suggest_episodes`](Self::suggest_episodes)
    /// suggestion of titles of at least `min_secs`.
    pub fn resolve_episodes(
        &self,
        audio: &StreamFilter,
        presentation: Option<&str>,
        min_secs: f64,
    ) -> Resolved {
        if self.titles.len() <= 1 {
            return Resolved::Run {
                titles: (0..self.titles.len()).collect(),
                episodes: false,
            };
        }
        match self.episode_roster() {
            Ok(members) => {
                let roster = self.representatives(members, &self.scores(audio, presentation));
                match roster.len() {
                    0 | 1 => Resolved::Run {
                        titles: self.main_title(audio, presentation).into_iter().collect(),
                        episodes: false,
                    },
                    _ => Resolved::Run {
                        titles: roster,
                        episodes: true,
                    },
                }
            }
            Err(reason) => {
                let suggestion = self.suggest_episodes(audio, presentation, min_secs);
                Resolved::Confirm {
                    suggested: suggestion.suggested,
                    clusters: suggestion.clusters,
                    alternates: suggestion.alternates,
                    reason,
                }
            }
        }
    }

    /// Operator choice, in the operator's order: always `Run`. Out-of-range and repeated
    /// indices are dropped; with `episodes`, exact-identity aliases collapse to the first.
    pub fn resolve_explicit(&self, titles: &[usize], episodes: bool) -> Resolved {
        let mut seen = HashSet::new();
        let mut identities = HashSet::new();
        let titles = (titles.iter().copied())
            .filter(|&index| index < self.titles.len() && seen.insert(index))
            .filter(|&index| match &self.titles[index].presentation {
                Some(identity) if episodes => identities.insert(identity),
                _ => true,
            })
            .collect();
        Resolved::Run { titles, episodes }
    }

    // Each title's coverage of the wanted languages: the presentation language, else `audio`.
    fn scores(&self, audio: &StreamFilter, presentation: Option<&str>) -> Vec<usize> {
        let presentation_audio =
            presentation.map(|language| StreamFilter::Langs(vec![language.to_string()]));
        let preference =
            crate::streams::AudioPreference::new(presentation_audio.as_ref().unwrap_or(audio));
        if preference.is_empty() {
            return vec![0; self.titles.len()];
        }
        self.titles
            .iter()
            .map(|title| {
                let languages: Vec<_> = (title.audio_tags.iter())
                    .map(|tag| crate::streams::stream_lang(tag))
                    .collect();
                preference.score_languages(&languages)
            })
            .collect()
    }

    fn representatives(&self, indices: Vec<usize>, scores: &[usize]) -> Vec<usize> {
        let mut groups = HashMap::new();
        let mut chosen: Vec<usize> = Vec::new();
        for index in indices {
            if let Some(identity) = &self.titles[index].presentation {
                if let Some(&slot) = groups.get(identity) {
                    if scores[index] > scores[chosen[slot]] {
                        chosen[slot] = index;
                    }
                    continue;
                }
                groups.insert(identity, chosen.len());
            }
            chosen.push(index);
        }
        chosen
    }

    fn episode_roster(&self) -> Result<Vec<usize>, SelectionReviewReason> {
        let mut source = None;
        let mut members = Vec::new();
        let mut observed = 0;
        let mut ids = HashSet::new();
        let mut by_order = HashMap::new();
        let mut by_identity = HashMap::new();
        for title in &self.titles {
            let EpisodeEvidence::Authored {
                roster,
                title_count,
                ordinal,
            } = &title.evidence.episodes
            else {
                continue;
            };
            if roster.trim().is_empty() || !ids.insert(title.playlist_id) {
                return Err(SelectionReviewReason::InvalidEpisodeRoster);
            }
            if *title_count != self.titles.len() {
                return Err(SelectionReviewReason::IncompleteEpisodeRoster);
            }
            if source.is_some_and(|previous| previous != roster) {
                return Err(SelectionReviewReason::ConflictingEpisodeRoster);
            }
            source = Some(roster);
            observed += 1;
            if let Some(ordinal) = *ordinal {
                if let Some(previous) = by_order.insert(ordinal, title.index) {
                    let identity = title.presentation.as_ref();
                    if identity.is_none() || identity != self.titles[previous].presentation.as_ref()
                    {
                        return Err(SelectionReviewReason::InvalidEpisodeRoster);
                    }
                }
                if let Some(identity) = &title.presentation
                    && by_identity
                        .insert(identity, ordinal)
                        .is_some_and(|old| old != ordinal)
                {
                    return Err(SelectionReviewReason::InvalidEpisodeRoster);
                }
                members.push((ordinal, title.index));
            }
        }
        if source.is_none() {
            return Err(SelectionReviewReason::MissingEpisodeRoster);
        }
        if observed != self.titles.len() {
            return Err(SelectionReviewReason::IncompleteEpisodeRoster);
        }
        if members.is_empty() {
            // A roster that names no episode proves nothing to select.
            return Err(SelectionReviewReason::IncompleteEpisodeRoster);
        }
        if !(0..by_order.len()).all(|ordinal| by_order.contains_key(&ordinal)) {
            return Err(SelectionReviewReason::InvalidEpisodeRoster);
        }
        members.sort_by_key(|&(ordinal, _)| ordinal);
        Ok(members.into_iter().map(|(_, index)| index).collect())
    }
}

#[cfg(test)]
#[path = "selection_episode_tests.rs"]
mod episode_tests;
#[cfg(test)]
#[path = "selection_suggest_tests.rs"]
mod suggest_tests;
#[cfg(test)]
#[path = "selection_tests.rs"]
mod tests;
#[cfg(test)]
#[path = "selection_variant_tests.rs"]
mod variant_tests;
