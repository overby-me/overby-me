use sd_basic::Errno;
use sd_basic::ether_addr_util::HwAddrData;
use sd_basic::time::USEC_PER_SEC;

use crate::sd_dhcp_duid::{DhcpDuid, SD_DUID_TYPE_LL, TEST_MACHINE_ID, dhcp_identifier_set_iaid};

#[test]
fn identifier_set_iaid() {
    let hw_addr = HwAddrData::new(b"ABC123").unwrap();
    let iaid_legacy = dhcp_identifier_set_iaid(None, &hw_addr, true);
    let iaid = dhcp_identifier_set_iaid(None, &hw_addr, false);
    assert_eq!(iaid_legacy, 0x8dde4ba8);
    assert_eq!(iaid.to_ne_bytes(), 0x8dde4ba8u32.to_le_bytes());
}

#[test]
fn duid() {
    let mut duid = DhcpDuid::default();
    assert!(!duid.is_set());
    assert_eq!(duid.get(), Err(Errno::EINVAL));
    assert_eq!(duid.get_raw(), Err(Errno::EINVAL));
    assert_eq!(duid.to_string(), Err(Errno::EINVAL));

    duid.set_ll(b"ABC123", libc::ARPHRD_ETHER).unwrap();
    assert_eq!(duid.get_raw(), Ok(&b"\0\x03\0\x01ABC123"[..]));
    assert_eq!(duid.get(), Ok((SD_DUID_TYPE_LL, &b"\0\x01ABC123"[..])));
    assert_eq!(duid.to_string().unwrap(), "DUID-LL:0001414243313233");
    assert_eq!(
        duid.set_ll(b"ABC12", libc::ARPHRD_ETHER),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        duid.set_ll(b"ABC123", libc::ARPHRD_INFINIBAND),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        duid.set_ll(b"ABC123", libc::ARPHRD_TUNNEL),
        Err(Errno::EOPNOTSUPP)
    );

    duid.set_llt(
        b"ABC123",
        libc::ARPHRD_ETHER,
        (946_684_800 + 0x12345) * USEC_PER_SEC,
    )
    .unwrap();
    assert_eq!(duid.get_raw(), Ok(&b"\0\x01\0\x01\0\0\x23\x45ABC123"[..]));

    duid.set_en_for(TEST_MACHINE_ID).unwrap();
    assert_eq!(
        duid.get_raw(),
        Ok(&b"\x00\x02\x00\x00\xab\x11\x61\x77\x40\xde\x13\x42\xc3\xa2"[..])
    );

    assert_eq!(duid.set(5, &[]), Err(Errno::EINVAL));
    assert_eq!(duid.set(5, &[0; 129]), Err(Errno::EINVAL));
    duid.set(5, &[0xab]).unwrap();
    assert_eq!(
        duid.to_string().unwrap(),
        if cfg!(target_endian = "little") {
            "0500:ab"
        } else {
            "0005:ab"
        }
    );
    assert_eq!(duid.set_raw(&[0; 2]), Err(Errno::EINVAL));
    duid.set_raw(&[0; 130]).unwrap();
    duid.clear();
    assert!(!duid.is_set());
}
