//! A null read test (`disc://` to `null://`) reads the disc every time it is run.
#![cfg(unix)]

use freemkv_engine::{Held, NoopSink, Plan, RunWith, run_with};
use libfreemkv::disc::DiscRegion;
use libfreemkv::{ContentFormat, Disc, DiscFormat};

const SECTORS: u32 = 4096;

// A clean drive that counts the sectors read from it.
struct Counted(u64);
impl libfreemkv::SectorSource for Counted {
    fn capacity_sectors(&self) -> u32 {
        SECTORS
    }
    fn read_sectors(
        &mut self,
        _lba: u32,
        count: u16,
        buf: &mut [u8],
        _recovery: bool,
    ) -> libfreemkv::Result<usize> {
        self.0 += u64::from(count);
        let n = usize::from(count) * 2048;
        buf[..n].fill(0);
        Ok(n)
    }
}

fn disc() -> Disc {
    Disc {
        volume_id: "NULLTEST".into(),
        meta_title: None,
        format: DiscFormat::BluRay,
        capacity_sectors: SECTORS,
        capacity_bytes: u64::from(SECTORS) * 2048,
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

// The second run follows a finished one; before the third its folder is removed.
#[test]
fn every_null_read_test_reads_the_disc() {
    let disc = disc();
    let map = disc.mapfile_for(libfreemkv::io::null_device());
    let folder = map.parent().unwrap();
    for run in 1..=3 {
        if run == 3 {
            std::fs::remove_dir_all(folder).unwrap();
        }
        let mut drive = Counted(0);
        let plan = Plan {
            source: "disc://".into(),
            dest: "null://".into(),
            raw: true,
            ..Plan::default()
        };
        let with = RunWith {
            held: Some(Held::Disc {
                disc: &disc,
                reader: &mut drive,
            }),
            ..RunWith::default()
        };
        run_with(&plan, with, &NoopSink).unwrap_or_else(|e| panic!("run {run}: {e}"));
        assert!(drive.0 >= u64::from(SECTORS), "run {run} read {}", drive.0);
    }
    std::fs::remove_dir_all(folder).unwrap();
}
