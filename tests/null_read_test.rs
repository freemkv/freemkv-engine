//! A null read test (`disc://` to `null://`) reads the disc every time it is run.
#![cfg(unix)]

#[path = "common/disc.rs"]
mod disc;
#[path = "common/fn_reader.rs"]
mod fn_reader;

use disc::blank_disc;
use fn_reader::fn_reader;
use freemkv_engine::{Disc, DiscFormat};
use freemkv_engine::{Held, NoopSink, Plan, RunWith, run_with};

const SECTORS: u32 = 4096;

fn disc() -> Disc {
    Disc {
        volume_id: "NULLTEST".into(),
        format: DiscFormat::BluRay,
        ..blank_disc(SECTORS)
    }
}

// The second run follows a finished one; before the third its folder is removed.
#[test]
fn every_null_read_test_reads_the_disc() {
    let disc = disc();
    let map = disc.mapfile_for(freemkv_engine::io::null_device());
    let folder = map.parent().unwrap();
    for run in 1..=3 {
        if run == 3 {
            std::fs::remove_dir_all(folder).unwrap();
        }
        let mut sectors_read = 0;
        let mut drive = fn_reader(SECTORS, |_, count, buf| {
            sectors_read += u32::from(count);
            buf.fill(0);
            Ok(())
        });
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
        assert!(sectors_read >= SECTORS, "run {run} read {sectors_read}");
    }
    std::fs::remove_dir_all(folder).unwrap();
}
