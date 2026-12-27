use sd_tpm2::tpm2_event_log::EV_SEPARATOR;

use super::*;

const SHA1: u16 = 4;
const SHA256: u16 = 0xb;

fn header(algorithms: &[(u16, u16)]) -> Vec<u8> {
    let mut id = SPEC_ID_SIGNATURE.to_vec();
    id.extend([0, 0, 0, 0, 0, 2, 105, 2]);
    id.extend((algorithms.len() as u32).to_le_bytes());
    for (a, size) in algorithms {
        id.extend(a.to_le_bytes());
        id.extend(size.to_le_bytes());
    }
    id.push(0);
    let mut log = [0u32.to_le_bytes(), EV_NO_ACTION.to_le_bytes()].concat();
    log.extend([0; 20]);
    log.extend((id.len() as u32).to_le_bytes());
    log.extend(id);
    log
}

fn event(digests: &[(u16, usize)], payload: &[u8]) -> Vec<u8> {
    let mut e = [7u32.to_le_bytes(), EV_SEPARATOR.to_le_bytes()].concat();
    e.extend((digests.len() as u32).to_le_bytes());
    for (a, size) in digests {
        e.extend(a.to_le_bytes());
        e.extend(vec![*a as u8; *size]);
    }
    e.extend((payload.len() as u32).to_le_bytes());
    e.extend(payload);
    e
}

/// Some firmware has the digests in another order than announced.
#[test]
fn digests_in_any_order() {
    let mut log = header(&[(SHA1, 20), (SHA256, 32)]);
    log.extend(event(&[(SHA256, 32), (SHA1, 20)], b"payload"));
    log.extend(event(&[(SHA1, 20), (SHA256, 32)], b""));
    let h = validate_firmware_header(&log).unwrap();
    let first = validate_firmware_event(h.events, &h.algorithms)
        .unwrap()
        .unwrap();
    assert_eq!(
        (first.pcr, first.event_type, first.payload),
        (7, EV_SEPARATOR, &b"payload"[..])
    );
    assert_eq!(
        first.digests(&h.algorithms).unwrap(),
        [
            (SHA256, &[SHA256 as u8; 32][..]),
            (SHA1, &[SHA1 as u8; 20][..])
        ]
    );
    let second = validate_firmware_event(first.next, &h.algorithms)
        .unwrap()
        .unwrap();
    assert!(second.payload.is_empty());
    assert!(
        validate_firmware_event(second.next, &h.algorithms)
            .unwrap()
            .is_none()
    );
}

#[test]
fn algorithms_that_were_not_announced() {
    let mut log = header(&[(SHA1, 20)]);
    log.extend(event(&[(0x77, 20)], b""));
    let h = validate_firmware_header(&log).unwrap();
    let e = validate_firmware_event(h.events, &h.algorithms)
        .unwrap()
        .unwrap();
    assert_eq!(e.digests(&h.algorithms), Err(Errno::EBADMSG));
}

/// Wherever the log ends, it is an error or the end, and never a panic.
#[test]
fn truncated_anywhere() {
    let mut log = header(&[(SHA1, 20), (SHA256, 32)]);
    let header_size = log.len();
    log.extend(event(&[(SHA1, 20), (SHA256, 32)], b"payload"));
    for n in 0..log.len() {
        match validate_firmware_header(&log[..n]) {
            Err(e) => assert!(n < header_size && e == Errno::EBADMSG),
            Ok(h) => {
                let r = validate_firmware_event(h.events, &h.algorithms).map(|e| e.is_none());
                assert_eq!(
                    r,
                    if n == header_size {
                        Ok(true)
                    } else {
                        Err(Errno::EBADMSG)
                    },
                    "{n}"
                );
            }
        }
    }
}

#[test]
fn headers_that_make_no_sense() {
    let bad = |log: &[u8]| assert_eq!(validate_firmware_header(log).err(), Some(Errno::EBADMSG));
    bad(&header(&[]));
    // SHA1 has no 32 bytes
    bad(&header(&[(SHA1, 32)]));
    let good = header(&[(SHA1, 20)]);
    for i in [0, 4, 8, 27, 32, 47, good.len() - 1] {
        let mut log = good.clone();
        log[i] ^= 1;
        bad(&log);
    }
    // An algorithm we do not know is fine.
    assert!(validate_firmware_header(&header(&[(SHA1, 20), (0x77, 1)])).is_ok());
}
