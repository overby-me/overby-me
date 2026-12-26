use super::*;

#[test]
fn addresses_parse() {
    use HwAddrLength::*;
    for (s, length, expected) in [
        ("10.0.0.1", Known, Some("0a:00:00:01")),
        ("10.0.0.1", Exactly(4), Some("0a:00:00:01")),
        ("192.168.0.1", Known, Some("c0:a8:00:01")),
        ("192.168.0.1", Exactly(4), Some("c0:a8:00:01")),
        (
            "::",
            Known,
            Some("00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00"),
        ),
        (
            "::",
            Exactly(16),
            Some("00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00"),
        ),
        (
            "::1",
            Known,
            Some("00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:01"),
        ),
        (
            "::1",
            Exactly(16),
            Some("00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:01"),
        ),
        (
            "1234::",
            Known,
            Some("12:34:00:00:00:00:00:00:00:00:00:00:00:00:00:00"),
        ),
        (
            "1234::",
            Exactly(16),
            Some("12:34:00:00:00:00:00:00:00:00:00:00:00:00:00:00"),
        ),
        (
            "12:34::56",
            Known,
            Some("00:12:00:34:00:00:00:00:00:00:00:00:00:00:00:56"),
        ),
        (
            "12:34::56",
            Exactly(16),
            Some("00:12:00:34:00:00:00:00:00:00:00:00:00:00:00:56"),
        ),
        (
            "12aa:34::56",
            Known,
            Some("12:aa:00:34:00:00:00:00:00:00:00:00:00:00:00:56"),
        ),
        (
            "12aa:34::56",
            Exactly(16),
            Some("12:aa:00:34:00:00:00:00:00:00:00:00:00:00:00:56"),
        ),
        (
            "1234:5678:90ab:cdef:1234:5678:90ab:cdef",
            Known,
            Some("12:34:56:78:90:ab:cd:ef:12:34:56:78:90:ab:cd:ef"),
        ),
        (
            "1234:5678:90ab:cdef:1234:5678:90ab:cdef",
            Exactly(16),
            Some("12:34:56:78:90:ab:cd:ef:12:34:56:78:90:ab:cd:ef"),
        ),
        ("12.34", Known, Some("00:12:00:34")),
        ("12.34", Exactly(4), Some("00:12:00:34")),
        ("12.34", Any, Some("00:12:00:34")),
        ("12.34.56", Known, Some("00:12:00:34:00:56")),
        ("12.34.56", Exactly(6), Some("00:12:00:34:00:56")),
        ("12.34.56", Any, Some("00:12:00:34:00:56")),
        ("12.34.56.78", Known, Some("0c:22:38:4e")),
        ("12.34.56.78", Exactly(4), Some("0c:22:38:4e")),
        ("12.34.56.78", Exactly(8), Some("00:12:00:34:00:56:00:78")),
        ("12.34.56.78", Any, Some("00:12:00:34:00:56:00:78")),
        ("12.34.56.78.90", Known, None),
        (
            "12.34.56.78.90",
            Exactly(10),
            Some("00:12:00:34:00:56:00:78:00:90"),
        ),
        ("12.34.56.78.90", Any, Some("00:12:00:34:00:56:00:78:00:90")),
        ("aabb.ccdd", Known, Some("aa:bb:cc:dd")),
        ("aabb.ccdd", Exactly(4), Some("aa:bb:cc:dd")),
        ("aabb.ccdd", Any, Some("aa:bb:cc:dd")),
        ("aabb.ccdd.eeff", Known, Some("aa:bb:cc:dd:ee:ff")),
        ("aabb.ccdd.eeff", Exactly(6), Some("aa:bb:cc:dd:ee:ff")),
        ("aabb.ccdd.eeff", Any, Some("aa:bb:cc:dd:ee:ff")),
        ("12:34", Known, None),
        ("12:34", Exactly(2), Some("12:34")),
        ("12:34", Any, Some("12:34")),
        ("12:34:56:78:90:ab", Known, Some("12:34:56:78:90:ab")),
        ("12:34:56:78:90:ab", Exactly(6), Some("12:34:56:78:90:ab")),
        ("12:34:56:78:90:ab", Any, Some("12:34:56:78:90:ab")),
        (
            "12:34:56:78:90:ab:cd:ef",
            Known,
            Some("00:12:00:34:00:56:00:78:00:90:00:ab:00:cd:00:ef"),
        ),
        (
            "12:34:56:78:90:ab:cd:ef",
            Exactly(8),
            Some("12:34:56:78:90:ab:cd:ef"),
        ),
        (
            "12:34:56:78:90:ab:cd:ef",
            Exactly(16),
            Some("00:12:00:34:00:56:00:78:00:90:00:ab:00:cd:00:ef"),
        ),
        (
            "12:34:56:78:90:ab:cd:ef",
            Any,
            Some("12:34:56:78:90:ab:cd:ef"),
        ),
        (
            "12:34:56:78:90:AB:CD:EF",
            Known,
            Some("00:12:00:34:00:56:00:78:00:90:00:ab:00:cd:00:ef"),
        ),
        (
            "12:34:56:78:90:AB:CD:EF",
            Exactly(8),
            Some("12:34:56:78:90:ab:cd:ef"),
        ),
        (
            "12:34:56:78:90:AB:CD:EF",
            Exactly(16),
            Some("00:12:00:34:00:56:00:78:00:90:00:ab:00:cd:00:ef"),
        ),
        (
            "12:34:56:78:90:AB:CD:EF",
            Any,
            Some("12:34:56:78:90:ab:cd:ef"),
        ),
        ("12-34", Known, None),
        ("12-34", Exactly(2), Some("12:34")),
        ("12-34", Any, Some("12:34")),
        ("12-34-56-78-90-ab-cd-ef", Known, None),
        (
            "12-34-56-78-90-ab-cd-ef",
            Exactly(8),
            Some("12:34:56:78:90:ab:cd:ef"),
        ),
        (
            "12-34-56-78-90-ab-cd-ef",
            Any,
            Some("12:34:56:78:90:ab:cd:ef"),
        ),
        ("12-34-56-78-90-AB-CD-EF", Known, None),
        (
            "12-34-56-78-90-AB-CD-EF",
            Exactly(8),
            Some("12:34:56:78:90:ab:cd:ef"),
        ),
        (
            "12-34-56-78-90-AB-CD-EF",
            Any,
            Some("12:34:56:78:90:ab:cd:ef"),
        ),
        ("", Any, None),
        ("12", Any, None),
        ("12.", Any, None),
        ("12.34.", Any, None),
        (".12", Any, None),
        (".12.34", Any, None),
        ("12.34:56", Any, None),
        ("1234:56", Any, None),
        ("1234:56", Any, None),
        ("12:34:", Any, None),
        (":12:34", Any, None),
        ("::1", Any, None),
        ("aa:bb-cc", Any, None),
        ("aa:xx", Any, None),
        ("aa bb", Any, None),
    ] {
        let r = parse_hw_addr_full(s, length).ok();
        assert_eq!(
            r.as_ref().map(hw_addr_to_string).as_deref(),
            expected,
            "{s} {length:?}"
        );
    }
    let long = ["01"; 32].join(":");
    assert_eq!(parse_hw_addr_full(&long, Any).unwrap().bytes().len(), 32);
    assert_eq!(
        parse_hw_addr_full(&format!("{long}:01"), Any),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        parse_ether_addr("01:23:45:67:89:aB"),
        Ok([1, 0x23, 0x45, 0x67, 0x89, 0xab])
    );
    assert_eq!(parse_ether_addr("01:23:45:67:89"), Err(Errno::EINVAL));
}

#[test]
fn ethernet_addresses_are_classified() {
    let flags = |a: &EtherAddr| {
        [
            ether_addr_is_null(a),
            ether_addr_is_broadcast(a),
            ether_addr_is_multicast(a),
            ether_addr_is_unicast(a),
            ether_addr_is_local(a),
            ether_addr_is_global(a),
        ]
    };
    assert_eq!(
        flags(&ETHER_ADDR_NULL),
        [true, false, false, true, false, true]
    );
    assert_eq!(flags(&[0xff; 6]), [false, true, true, false, true, false]);
    let mut a = [0x01, 0x23, 0x34, 0x56, 0x78, 0x9a];
    assert_eq!(flags(&a), [false, false, true, false, false, true]);
    ether_addr_mark_random(&mut a);
    assert_eq!(flags(&a), [false, false, false, true, true, false]);
    assert_eq!(ether_addr_to_string(&a), "02:23:34:56:78:9a");
}

#[test]
fn validity_depends_on_the_interface() {
    let new = |b: &[u8]| HwAddrData::new(b).unwrap();
    assert!(hw_addr_is_valid(
        &new(&[2, 0, 0, 0, 0, 1]),
        libc::ARPHRD_ETHER
    ));
    assert!(!hw_addr_is_valid(&new(&[0; 6]), libc::ARPHRD_ETHER));
    assert!(!hw_addr_is_valid(&new(&[0xff; 6]), libc::ARPHRD_ETHER));
    assert!(!hw_addr_is_valid(&new(&[1; 4]), libc::ARPHRD_ETHER));
    let mut b = [1; 20];
    assert!(hw_addr_is_valid(&new(&b), libc::ARPHRD_INFINIBAND));
    b[12..].fill(0);
    assert!(!hw_addr_is_valid(&new(&b), libc::ARPHRD_INFINIBAND));
    assert_eq!(HwAddrData::new(&[0; 33]), Err(Errno::EINVAL));

    let mut a = HwAddrData::default();
    assert_eq!(
        hw_addr_ensure_broadcast(&mut a, libc::ARPHRD_LOOPBACK),
        Err(Errno::EAFNOSUPPORT)
    );
    hw_addr_ensure_broadcast(&mut a, libc::ARPHRD_INFINIBAND).unwrap();
    assert_eq!(
        hw_addr_to_string_full(&a, false),
        "00ffffffff12401b0000000000000000ffffffff"
    );
    hw_addr_ensure_broadcast(&mut a, libc::ARPHRD_ETHER).unwrap();
    assert_eq!(a.bytes().len(), 20);
}
