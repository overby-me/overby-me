use std::hash::{DefaultHasher, Hash, Hasher};

use sd_basic::Errno;
use sd_varlink::json::{DispatchFlags, Value};

use crate::sd_dhcp_client_id::{DhcpClientId, dispatch_client_id};
use crate::sd_dhcp_duid::DhcpDuid;

fn id(raw: &[u8]) -> DhcpClientId {
    let mut id = DhcpClientId::default();
    id.set_raw(raw).unwrap();
    id
}

fn hash(id: &DhcpClientId) -> u64 {
    let mut state = DefaultHasher::new();
    id.hash(&mut state);
    state.finish()
}

#[test]
fn client_id_hash() {
    let (a, b) = (id(b"abcd"), id(b"abcd"));
    assert_eq!(a, b);
    assert_eq!(hash(&a), hash(&b));
    assert_ne!(id(b"abc"), b);
    assert_ne!(a, id(b"abc"));
    assert_ne!(a, id(b"abce"));
    assert!(id(b"abc") < a && a < id(b"abce"));
}

#[test]
fn client_id_to_string() {
    for (raw, expected) in [
        (&b"\0hoge"[..], "hoge"),
        (b"\0ho\x01ge", "DATA"),
        (b"\0\xff\xfe", "DATA"),
        (b"\x01ABC123", "41:42:43:31:32:33"),
        (b"\x01ABC12", "ETHER"),
        (b"\x20ABC123", "ARP/LL"),
        (b"\xff\0\x01\x02", "IAID/DUID"),
        (b"\xff\x01\x02\x03\x04\0\x03", "IAID:0x1020304/DUID"),
    ] {
        assert_eq!(DhcpClientId::to_string_from_raw(raw).unwrap(), expected);
    }
    assert_eq!(DhcpClientId::to_string_from_raw(&[0]), Err(Errno::EINVAL));
    assert_eq!(DhcpClientId::default().to_string(), Err(Errno::EINVAL));
}

#[test]
fn client_id_set() {
    let mut a = DhcpClientId::default();
    assert!(!a.is_set());
    assert_eq!(a.set(0, &[]), Err(Errno::EINVAL));
    assert_eq!(a.set(0, &[0; 255]), Err(Errno::EINVAL));
    a.set(3, &[0; 254]).unwrap();
    assert_eq!(a.get(), Ok((3, &[0; 254][..])));

    let mut duid = DhcpDuid::default();
    assert_eq!(a.set_iaid_duid(1, &duid), Err(Errno::ESTALE));
    duid.set_raw(b"\0\x02hoge").unwrap();
    a.set_iaid_duid(0x01020304, &duid).unwrap();
    assert_eq!(a.get_raw(), Ok(&b"\xff\x01\x02\x03\x04\0\x02hoge"[..]));

    dispatch_client_id(
        "x",
        &Value::from(vec![1, 2, 3]),
        DispatchFlags::empty(),
        &mut a,
    )
    .unwrap();
    assert_eq!(a, id(&[1, 2, 3]));
    let r = dispatch_client_id("x", &Value::from(vec![1]), DispatchFlags::empty(), &mut a);
    assert_eq!(r, Err(Errno::EINVAL));
}
