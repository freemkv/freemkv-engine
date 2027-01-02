//! The title order of the `titles` crate, as methods of [`Disc`].

use super::{Disc, DiscTitle};
use crate::labels::FeaturePlaylistHint;
use std::cmp::Ordering;
use titles::TitleRank;

impl Disc {
    /// The keys of [`Self::canonical_title_order`], highest priority first, as diagnostic tokens.
    pub const CANONICAL_TITLE_ORDER_KEYS: &'static [&'static str] =
        titles::CANONICAL_TITLE_ORDER_KEYS;

    /// The keys [`Self::main_feature_order`] puts on top of
    /// [`Self::CANONICAL_TITLE_ORDER_KEYS`], highest priority first, as diagnostic tokens.
    pub const MAIN_FEATURE_ORDER_KEYS: &'static [&'static str] = titles::MAIN_FEATURE_ORDER_KEYS;

    /// [`titles::canonical_title_order`]: two titles by their contents alone.
    pub fn canonical_title_order(a: &DiscTitle, b: &DiscTitle, capacity_bytes: u64) -> Ordering {
        titles::canonical_title_order(a, b, capacity_bytes)
    }

    /// [`titles::rank_titles`]: what sets each title apart from the others of its disc.
    pub fn rank_titles(
        titles: &[DiscTitle],
        hint: Option<&FeaturePlaylistHint>,
        nav_feature: Option<u16>,
    ) -> Vec<TitleRank> {
        titles::rank_titles(titles, hint, nav_feature)
    }

    /// [`titles::main_feature_order`]: two titles and their [`Self::rank_titles`].
    pub fn main_feature_order(
        a: &DiscTitle,
        b: &DiscTitle,
        capacity_bytes: u64,
        ra: &TitleRank,
        rb: &TitleRank,
    ) -> Ordering {
        titles::main_feature_order(a, b, capacity_bytes, ra, rb)
    }
}
