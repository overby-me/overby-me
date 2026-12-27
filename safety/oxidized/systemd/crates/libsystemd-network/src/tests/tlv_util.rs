use sd_basic::Errno;
use sd_basic::random_util::random_bytes_allocate_iovec;
use sd_varlink::json;

use crate::sd_dhcp_protocol::{SD_DHCP_OPTION_END, SD_DHCP_OPTION_PAD};
use crate::tlv_util::{TLV_TAG_END, TLV_TAG_PAD, Tlv, TlvFlags};

const U8_MAX: usize = u8::MAX as usize;

#[test]
fn tlv_constant() {
    assert_eq!(TLV_TAG_PAD, u32::from(SD_DHCP_OPTION_PAD));
    assert_eq!(TLV_TAG_END, u32::from(SD_DHCP_OPTION_END));
}

#[test]
fn tlv() {
    let mut tlv = Tlv::new(TlvFlags::DHCP4);
    let [data0, data1, data2a, data2b, data3, data4] =
        [0, 111, 123, 321, 333, 444].map(random_bytes_allocate_iovec);

    for (tag, data) in [
        (10, &data0),
        (11, &data1),
        (22, &data2a),
        (22, &data2b),
        (33, &data3),
        (44, &data4),
    ] {
        tlv.append(tag, data).unwrap();
    }
    assert_eq!(tlv.append(0x00, &data4), Err(Errno::EINVAL));
    assert_eq!(tlv.append(0xff, &data4), Err(Errno::EINVAL));
    assert_eq!(tlv.iter().count(), 5);

    tlv.remove(44);
    assert_eq!(tlv.iter().count(), 4);
    tlv.remove(55);
    assert_eq!(tlv.iter().count(), 4);

    let mut tlv_copy = Tlv::new(TlvFlags::DHCP4);
    tlv_copy.append_tlv(&tlv).unwrap();
    assert!(tlv_copy.iter().eq(tlv.iter()));

    assert!(Tlv::new(TlvFlags::DHCP4).is_empty());
    assert!(!tlv.is_empty());

    for tag in [10, 11, 22, 33] {
        assert!(tlv.contains(tag));
    }
    assert!(!tlv.contains(44));

    assert_eq!(tlv.get_all(10).unwrap(), [&data0[..]]);
    assert_eq!(tlv.get_all(11).unwrap(), [&data1[..]]);
    assert_eq!(
        tlv.get_all(22).unwrap(),
        [&data2a[..], &data2b[..U8_MAX], &data2b[U8_MAX..]]
    );
    assert_eq!(
        tlv.get_all(33).unwrap(),
        [&data3[..U8_MAX], &data3[U8_MAX..]]
    );
    assert!(tlv.get_all(44).is_none());

    assert_eq!(tlv.get(10).unwrap(), data0);
    assert_eq!(tlv.get_full(10, 0).unwrap(), data0);
    assert_eq!(tlv.get_full(10, 123), Err(Errno::ENODATA));

    assert_eq!(tlv.get(11).unwrap(), data1);
    assert_eq!(tlv.get_full(11, data1.len()).unwrap(), data1);
    assert_eq!(tlv.get_full(11, 123), Err(Errno::ENODATA));

    assert_eq!(tlv.get(22).unwrap(), data2a);
    assert_eq!(tlv.get_full(22, data2a.len()).unwrap(), data2a);
    assert_eq!(tlv.get_full(22, data2b.len()), Err(Errno::ENODATA));
    assert_eq!(tlv.get_full(22, U8_MAX).unwrap(), &data2b[..U8_MAX]);
    assert_eq!(
        tlv.get_full(22, data2b.len() - U8_MAX).unwrap(),
        &data2b[U8_MAX..]
    );

    assert_eq!(tlv.get(33).unwrap(), &data3[..U8_MAX]);
    assert_eq!(tlv.get_full(33, data3.len()), Err(Errno::ENODATA));
    assert_eq!(tlv.get_full(33, U8_MAX).unwrap(), &data3[..U8_MAX]);
    assert_eq!(
        tlv.get_full(33, data3.len() - U8_MAX).unwrap(),
        &data3[U8_MAX..]
    );

    assert_eq!(tlv.get(44), Err(Errno::ENODATA));

    assert_eq!(tlv.get_alloc(10).unwrap(), data0);
    assert_eq!(tlv.get_alloc(11).unwrap(), data1);
    assert_eq!(
        tlv.get_alloc(22).unwrap(),
        [&data2a[..], &data2b[..]].concat()
    );
    assert_eq!(tlv.get_alloc(33).unwrap(), data3);
    assert_eq!(tlv.get_alloc(44), Err(Errno::ENODATA));

    let v = tlv.build().unwrap();
    let expected = [
        &[10, 0][..],
        &[11, 111],
        &data1,
        &[22, 123],
        &data2a,
        &[22, 255],
        &data2b[..U8_MAX],
        &[22, 66],
        &data2b[U8_MAX..],
        &[33, 255],
        &data3[..U8_MAX],
        &[33, 78],
        &data3[U8_MAX..],
        &[255],
    ]
    .concat();
    assert_eq!(v, expected);
    assert_eq!(tlv.size(), v.len());

    let mut tlv2 = Tlv::new(TlvFlags::DHCP4);
    tlv2.parse(&v).unwrap();
    assert!(tlv2.iter().eq(tlv.iter()));
    assert_eq!(tlv2.build().unwrap(), v);
}

#[test]
fn tlv_json() {
    let mut tlv = Tlv::new(TlvFlags::DHCP4_VENDOR_IDENTIFYING_OPTION);
    assert!(tlv.build_json().is_null());
    tlv.append(43793, b"hello").unwrap();
    tlv.append(1, b"").unwrap();
    tlv.append(43793, b"\0").unwrap();
    assert_eq!(
        tlv.build().unwrap(),
        b"\0\0\0\x01\0\0\0\xab\x11\x05hello\0\0\xab\x11\x01\0"
    );

    let v = tlv.build_json();
    let expected =
        r#"[{"tag":1,"data":""},{"tag":43793,"data":"68656c6c6f"},{"tag":43793,"data":"00"}]"#;
    assert_eq!(v, json::parse(expected, json::ParseFlags::empty()).unwrap());

    let mut tlv2 = Tlv::new(TlvFlags::DHCP4_VENDOR_IDENTIFYING_OPTION);
    tlv2.parse_json(&v).unwrap();
    assert!(tlv2.iter().eq(tlv.iter()));
}

#[test]
fn tlv_bad_input() {
    let parse = |flags, buf: &[u8]| Tlv::new(flags).parse(buf);
    assert_eq!(parse(TlvFlags::DHCP4, &[0, 0, 255, 7, 9]), Ok(()));
    assert_eq!(parse(TlvFlags::DHCP4, &[1]), Err(Errno::EBADMSG));
    assert_eq!(parse(TlvFlags::DHCP4, &[1, 2, 3]), Err(Errno::EBADMSG));
    assert_eq!(
        parse(TlvFlags::TAG_U16 | TlvFlags::LENGTH_U16, &[0, 1, 0, 1]),
        Err(Errno::EBADMSG)
    );
    assert_eq!(
        parse(TlvFlags::TAG_U16 | TlvFlags::LENGTH_U16, &[0, 1, 0, 1, 5]),
        Ok(())
    );
    assert_eq!(
        parse(TlvFlags::TAG_U32 | TlvFlags::LENGTH_U32, &[0, 1, 0]),
        Err(Errno::EBADMSG)
    );
    assert_eq!(
        parse(TlvFlags::DHCP4, &[1, 0].repeat(4097)),
        Err(Errno::E2BIG)
    );
    assert_eq!(
        Tlv::new(TlvFlags::DHCP4_SUBOPTION).append(1, &[0; 256]),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        Tlv::new(TlvFlags::DHCP4).append(256, &[]),
        Err(Errno::EINVAL)
    );
}
