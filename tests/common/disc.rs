use freemkv_engine::disc::DiscRegion;
use freemkv_engine::{ContentFormat, Disc, DiscFormat};

/// A clear UHD disc of `sectors` sectors, with no titles. A test names only what it changes:
/// `Disc { titles, ..blank_disc(4096) }`.
pub fn blank_disc(sectors: u32) -> Disc {
    Disc {
        volume_id: "T".into(),
        meta_title: None,
        format: DiscFormat::Uhd,
        capacity_sectors: sectors,
        capacity_bytes: u64::from(sectors) * 2048,
        layers: 1,
        titles: Vec::new(),
        region: DiscRegion::Free,
        aacs: None,
        css: None,
        encrypted: false,
        aacs_error: None,
        css_error: None,
        layer_map: None,
        content_format: ContentFormat::BdTs,
    }
}
