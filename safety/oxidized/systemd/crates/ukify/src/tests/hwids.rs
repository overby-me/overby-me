use super::*;

#[test]
fn uuids() {
    let id = parse_uuid("{0123456789abcdef-0123-456789ABCDEF}").unwrap();
    assert_eq!(id[..4], [1, 0x23, 0x45, 0x67]);
    assert_eq!(
        to_efi_guid(id),
        [
            0x67, 0x45, 0x23, 1, 0xab, 0x89, 0xef, 0xcd, 1, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd,
            0xef
        ]
    );
    assert_eq!(
        parse_uuid("urn:uuid:01234567-89ab-cdef-0123-456789abcdef").unwrap(),
        id
    );
    for bad in [
        "",
        "12",
        "0123456789abcdef0123456789abcdeg",
        "+123456789abcdef0123456789abcdef",
    ] {
        assert!(parse_uuid(bad).is_err(), "{bad}");
    }
}
