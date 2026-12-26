use super::*;
use libc::*;

#[test]
fn integers() {
    for i in [IPPROTO_TCP, IPPROTO_DCCP] {
        assert_eq!(
            ip_protocol_from_name(ip_protocol_to_name(i).unwrap()),
            Ok(i)
        );
        assert_eq!(parse_ip_protocol(&i.to_string()), Ok(i));
    }
    for (i, error) in [(-1, Errno::ERANGE), (1024 * 1024, Errno::EPROTONOSUPPORT)] {
        assert_eq!(ip_protocol_to_name(i), None);
        assert_eq!(parse_ip_protocol(&i.to_string()), Err(error));
    }
}

#[test]
fn strings() {
    for s in ["sctp", "udp"] {
        assert_eq!(
            ip_protocol_to_name(ip_protocol_from_name(s).unwrap()),
            Some(s)
        );
        assert_eq!(ip_protocol_to_name(parse_ip_protocol(s).unwrap()), Some(s));
    }
    for (s, error) in [
        ("hoge", Errno::EINVAL),
        ("-1", Errno::ERANGE),
        ("1000000000", Errno::EPROTONOSUPPORT),
    ] {
        assert_eq!(ip_protocol_from_name(s), Err(Errno::EINVAL));
        assert_eq!(parse_ip_protocol(s), Err(error));
    }
}

#[test]
fn parsing() {
    for (s, expected) in [
        ("sctp", Ok(IPPROTO_SCTP)),
        ("ScTp", Ok(IPPROTO_SCTP)),
        ("mptcp", Ok(IPPROTO_MPTCP)),
        ("MPTCP", Ok(IPPROTO_MPTCP)),
        ("ip", Ok(IPPROTO_IP)),
        ("", Ok(IPPROTO_IP)),
        ("1", Ok(1)),
        ("0", Ok(0)),
        ("-10", Err(Errno::ERANGE)),
        ("100000000", Err(Errno::EPROTONOSUPPORT)),
    ] {
        assert_eq!(parse_ip_protocol(s), expected, "{s}");
    }
    assert_eq!(parse_ip_protocol_full("-1", true), Err(Errno::ERANGE));
    assert_eq!(parse_ip_protocol_full("0", true), Ok(0));
    assert_eq!(parse_ip_protocol_full("11", true), Ok(11));
}
