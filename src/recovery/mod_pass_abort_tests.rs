use super::{Error, classify_pass_abort, is_damage_candidate};

#[test]
fn only_read_faults_and_halt_enter_damage_handling() {
    let io = || Error::IoError {
        source: std::io::Error::other("EIO"),
    };
    assert!(is_damage_candidate(&io()));
    assert!(is_damage_candidate(&Error::Halted));
    assert!(!is_damage_candidate(&Error::DecryptFailed));
    assert!(!is_damage_candidate(&Error::SourceTerminated));
    assert!(!is_damage_candidate(&Error::WholeDiscKeyMissing));
    let e7022 = Error::NoDiscKey {
        disc_hash: String::new(),
    };
    assert!(!is_damage_candidate(&e7022));
}

#[test]
fn non_read_errors_keep_their_own_code() {
    for e in [Error::DecryptFailed, Error::Halted, Error::SourceTerminated] {
        let code = e.code();
        assert_eq!(classify_pass_abort(e, 9).code(), code);
    }
}

// A disc changed or taken out (or a reset drive) is a SCSI error with its sense kept, not
// "clean the disc"; the NOT READY of a bad sector and a medium error still are.
#[test]
fn a_changed_or_missing_disc_is_not_a_dirty_disc() {
    use libfreemkv::ScsiSense;
    use libfreemkv::error::{E_DISC_READ, E_SCSI_ERROR};
    let forms = |sense_key, asc, ascq| {
        let sense = Some(ScsiSense {
            sense_key,
            asc,
            ascq,
        });
        [
            Error::DiscRead {
                sector: 9,
                status: Some(0x02),
                sense,
            },
            Error::ScsiError {
                opcode: 0x28,
                status: 0x02,
                sense,
            },
        ]
    };
    for (key, asc, ascq) in [(0x06, 0x28, 0x00), (0x06, 0x29, 0x00), (0x02, 0x3A, 0x00)] {
        for e in forms(key, asc, ascq) {
            let sense = e.scsi_sense().copied();
            let got = classify_pass_abort(e, 9);
            assert_eq!(got.code(), E_SCSI_ERROR, "{key}/{asc}: {got:?}");
            assert_eq!(got.scsi_sense().copied(), sense);
        }
    }
    for (key, asc, ascq) in [(0x02, 0x04, 0x3E), (0x03, 0x11, 0x05)] {
        for e in forms(key, asc, ascq) {
            assert_eq!(classify_pass_abort(e, 9).code(), E_DISC_READ);
        }
    }
}

#[test]
fn a_dead_bus_keeps_its_own_code() {
    use libfreemkv::error::{E_DEVICE_NOT_FOUND, E_IO_ERROR, E_SCSI_ERROR};
    let faults = [
        (
            Error::ScsiError {
                opcode: 0x28,
                status: libfreemkv::scsi::SCSI_STATUS_TRANSPORT_FAILURE,
                sense: None,
            },
            E_SCSI_ERROR,
        ),
        (
            Error::IoError {
                source: std::io::Error::other("ENODEV"),
            },
            E_IO_ERROR,
        ),
        (
            Error::DeviceNotFound {
                path: "/dev/sr0".into(),
            },
            E_DEVICE_NOT_FOUND,
        ),
    ];
    for (fault, code) in faults {
        assert_eq!(classify_pass_abort(fault, 9).code(), code);
    }
}

#[test]
fn a_raw_read_fault_is_anchored_to_its_block() {
    let sense = Some(libfreemkv::ScsiSense {
        sense_key: 0x03,
        asc: 0x11,
        ascq: 0x05,
    });
    let raw = Error::ScsiError {
        opcode: 0x28,
        status: 0x02,
        sense,
    };
    match classify_pass_abort(raw, 9) {
        Error::DiscRead {
            sector,
            status,
            sense: kept,
        } => assert_eq!((sector, status, kept), (9, Some(0x02), sense)),
        other => panic!("expected DiscRead, got {other:?}"),
    }
}
