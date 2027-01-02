use super::snap_to_sectors;

// Both mapfile ingresses must widen a range to whole sectors — an
// unaligned `pos` reaching a sector-addressed reader truncates the LBA
// and shifts real payload, recorded afterwards as Finished.
#[test]
fn a_range_widens_outward_to_the_whole_sectors_it_touches() {
    for (case, pos, len, want) in [
        ("aligned at 0", 0, 2048, (0, 2048)),
        ("aligned", 4096, 8192, (4096, 8192)),
        ("mid-sector start", 512, 1024, (0, 2048)),
        ("across a boundary", 2048 - 512, 1024, (0, 4096)),
        (
            "mid-sector start of a later sector",
            2048 + 512,
            512,
            (2048, 2048),
        ),
        (
            "one byte late, over two sectors",
            100 * 2048 + 1,
            3000,
            (100 * 2048, 4096),
        ),
        ("both edges move", 1_000_000, 5_000, (999_424, 6144)),
        // Zero sectors would read nothing and count as a recovery.
        ("one byte", 1, 1, (0, 2048)),
        ("48 bytes within a sector", 1000, 48, (0, 2048)),
        ("empty: anchored, still empty", 700, 0, (0, 0)),
    ] {
        assert_eq!(snap_to_sectors(pos, len), want, "{case}");
    }
}

// The end is capped at the largest sector-aligned u64: a range past it must not wrap to a
// ~2^64-byte span, and no range below it may come back empty, as if there were nothing to read.
#[test]
fn only_what_a_u64_cannot_hold_is_cut_at_the_end_of_the_address_space() {
    let last = (u64::MAX / 2048) * 2048;
    // The final sector ends past u64::MAX, so no whole sector of it can be named.
    assert_eq!(snap_to_sectors(u64::MAX - 1023, 1024), (last, 0));
    assert_eq!(snap_to_sectors(last - 2048, 2048), (last - 2048, 2048));
    // Some 9 PB up, far below the cap.
    let pos = 10_000_000_000_000_000;
    assert_eq!(snap_to_sectors(pos, 2048), (pos, 2048));
}
