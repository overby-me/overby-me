use super::*;

/// `EFI_TCG2_TAGGED_EVENT` as C has it, packed.
#[test]
fn event() {
    let event = make_event(5, EV_EVENT_TAG, 1, &[&[1, 2, 3, 4], &[2, 0, 0, 0], b"xy"]).unwrap();
    assert_eq!(
        event,
        [
            28, 0, 0, 0, // the size of all of it
            14, 0, 0, 0, // that of the header
            1, 0, // its version
            5, 0, 0, 0, // the PCR
            6, 0, 0, 0, // the type
            1, 2, 3, 4, // the tag
            2, 0, 0, 0, // the size of the data
            b'x', b'y',
        ]
    );
}
