//! Upstream has no test of these. The replies are as `io.systemd.Resolve` sends them.

use super::*;

fn dispatch<T: Default>(f: json::DispatchFn<T>, text: &str, flags: DispatchFlags) -> Result<T> {
    let v = json::parse(text, json::ParseFlags::empty()).unwrap();
    let mut t = T::default();
    f("parameters", &v, flags, &mut t).map(|()| t)
}

fn parse<T: Default>(f: json::DispatchFn<T>, text: &str) -> Result<T> {
    dispatch(f, text, DispatchFlags::empty())
}

#[test]
fn error() {
    assert_eq!(
        parse(
            dispatch_resolve_error,
            r#"{"rcode":2,"extendedDNSErrorCode":6,"extendedDNSErrorMessage":"signature expired",
                "queryString":"foo.example","result":"validation-failed","somethingNew":true}"#,
        ),
        Ok(ResolveError {
            rcode: Some(2),
            ede_rcode: Some(6),
            ede_msg: Some("signature expired".into()),
            query_string: Some("foo.example".into()),
            result: Some("validation-failed".into()),
        })
    );
    for empty in ["{}", r#"{"rcode":null,"extendedDNSErrorCode":-22}"#] {
        assert_eq!(
            parse(dispatch_resolve_error, empty),
            Ok(ResolveError::default())
        );
    }
    assert_eq!(
        parse(dispatch_resolve_error, r#"{"queryString":7}"#),
        Err(Errno::EINVAL)
    );
}

#[test]
fn hostname_reply() {
    let address = |ifindex, address: &str| ResolvedAddress {
        ifindex,
        address: address.parse().unwrap(),
    };
    assert_eq!(
        parse(
            dispatch_resolve_hostname_reply,
            r#"{"addresses":[{"ifindex":2,"family":2,"address":[192,168,1,127]},
                             {"family":10,"address":[254,128,0,0,0,0,0,0,0,0,0,0,0,0,0,1]},
                             {"ifindex":0,"family":10,"address":"::1"}],
                "name":"example.com","flags":1048577}"#,
        ),
        Ok(ResolveHostnameReply {
            name: "example.com".into(),
            flags: 1048577,
            addresses: vec![
                address(2, "192.168.1.127"),
                address(0, "fe80::1"),
                address(0, "::1")
            ],
        })
    );

    for (invalid, e) in [
        (r#"{"name":"foo","addresses":[]}"#, Errno::ENXIO),
        (r#"{"name":null,"flags":0,"addresses":[]}"#, Errno::EINVAL),
        (
            r#"{"name":"foo","flags":0,"addresses":null}"#,
            Errno::EINVAL,
        ),
        (
            r#"{"name":"foo","flags":0,"addresses":[{"family":2}]}"#,
            Errno::ENXIO,
        ),
        (
            r#"{"name":"foo","flags":0,"addresses":[{"family":10,"address":[127,0,0,1]}]}"#,
            Errno::EINVAL,
        ),
        (
            r#"{"name":"foo","flags":0,"addresses":[{"family":2,"address":null}]}"#,
            Errno::EINVAL,
        ),
        (
            r#"{"name":"foo","flags":0,"addresses":[{"ifindex":-1,"family":2,"address":[127,0,0,1]}]}"#,
            Errno::EINVAL,
        ),
    ] {
        assert_eq!(
            parse(dispatch_resolve_hostname_reply, invalid),
            Err(e),
            "{invalid}"
        );
    }
}

#[test]
fn address_reply() {
    assert_eq!(
        parse(
            dispatch_resolve_address_reply,
            r#"{"names":[{"ifindex":3,"name":"a.local"},{"name":"b.local"}],"flags":8}"#,
        ),
        Ok(ResolveAddressReply {
            flags: 8,
            names: vec![
                ResolvedName {
                    ifindex: 3,
                    name: "a.local".into(),
                },
                ResolvedName {
                    ifindex: 0,
                    name: "b.local".into(),
                },
            ],
        })
    );
    // Extensions are fine below the top as well.
    assert!(
        parse(
            dispatch_resolve_address_reply,
            r#"{"names":[{"name":"a","new":1}],"flags":8}"#
        )
        .is_ok()
    );
    assert_eq!(
        parse(
            dispatch_resolve_address_reply,
            r#"{"names":[{"ifindex":3}],"flags":8}"#
        ),
        Err(Errno::ENXIO)
    );
}

#[test]
fn record_reply() {
    assert_eq!(
        parse(
            dispatch_resolve_record_reply,
            r#"{"rrs":[{"ifindex":1,"rr":{"key":{"class":1,"type":1,"name":"foo"},"address":[10,0,0,1]},
                        "raw":"A2ZvbwAAAQABAAAAAAAECgAAAQ=="}],"flags":1}"#,
        ),
        Ok(ResolveRecordReply {
            flags: 1,
            records: vec![ResolvedRecord {
                ifindex: 1,
                raw: b"\x03foo\0\0\x01\0\x01\0\0\0\0\0\x04\x0a\0\0\x01".to_vec(),
            }],
        })
    );
    assert_eq!(
        parse(
            dispatch_resolve_record_reply,
            r#"{"rrs":[{"raw":"%"}],"flags":1}"#
        ),
        Err(Errno::EINVAL)
    );
}

#[test]
fn service_reply() {
    assert_eq!(
        parse(
            dispatch_resolve_service_reply,
            r#"{"services":[{"priority":1,"weight":2,"port":80,"hostname":"h.local","canonicalName":null,
                             "addresses":[{"family":2,"address":[10,0,0,1]}]},
                            {"priority":0,"weight":0,"port":81,"hostname":"i.local","canonicalName":"j.local"}],
                "txt":["a=b"],"canonical":{"name":"My Web","type":"_http._tcp","domain":"local"},"flags":16}"#,
        ),
        Ok(ResolveServiceReply {
            services: vec![
                ResolvedService {
                    priority: 1,
                    weight: 2,
                    port: 80,
                    hostname: "h.local".into(),
                    canonical_name: None,
                    addresses: vec![ResolvedAddress {
                        ifindex: 0,
                        address: "10.0.0.1".parse().unwrap(),
                    }],
                },
                ResolvedService {
                    port: 81,
                    hostname: "i.local".into(),
                    canonical_name: Some("j.local".into()),
                    ..Default::default()
                },
            ],
            txt: vec!["a=b".into()],
            canonical: ResolvedCanonical {
                name: Some("My Web".into()),
                type_: "_http._tcp".into(),
                domain: "local".into(),
            },
            flags: 16,
        })
    );
    // Without TXT records and a name.
    let r = parse(
        dispatch_resolve_service_reply,
        r#"{"services":[],"txt":null,"canonical":{"type":"_http._tcp","domain":"local"},"flags":16}"#,
    )
    .unwrap();
    assert!(r.txt.is_empty() && r.canonical.name.is_none());
}
