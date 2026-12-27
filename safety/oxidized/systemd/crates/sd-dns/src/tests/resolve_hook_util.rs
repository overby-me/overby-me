//! Upstream has no test of these: what resolved sends to a hook, and what a hook like the one of networkd replies.

use std::net::Ipv4Addr;

use super::*;
use crate::dns_answer::{DnsAnswerFlags, dns_answer_add, dns_answer_new, dns_answer_to_json};
use crate::dns_rr::{DnsRData, dns_resource_record_new_full};
use crate::dns_type::{DNS_CLASS_IN, DNS_TYPE_A, DNS_TYPE_AAAA};
use sd_basic::{Errno, Result};
use sd_varlink::json::{self, DispatchFlags};

fn parse(text: &str) -> Result<ResolveRecordParameters> {
    let v = json::parse(text, json::ParseFlags::empty()).unwrap();
    let mut p = ResolveRecordParameters::default();
    json::dispatch(
        &v,
        RESOLVE_RECORD_PARAMETERS_DISPATCH_TABLE,
        DispatchFlags::empty(),
        &mut p,
    )?;
    Ok(p)
}

#[test]
fn parameters() {
    let p = parse(
        r#"{"question":[{"key":{"class":1,"type":1,"name":"foo"}},{"key":{"type":28,"name":"foo"}},
                        {"key":{"class":1,"type":1,"name":"FOO."}}]}"#,
    )
    .unwrap();
    let keys: Vec<_> = p
        .question
        .keys()
        .map(|k| (k.class, k.type_, k.name()))
        .collect();
    assert_eq!(
        keys,
        [
            (DNS_CLASS_IN, DNS_TYPE_A, "foo"),
            (DNS_CLASS_IN, DNS_TYPE_AAAA, "foo")
        ]
    );

    assert_eq!(parse("{}").err(), Some(Errno::ENXIO));
    let many = [r#"{"key":{"type":1,"name":"foo"}}"#; 129].join(",");
    assert_eq!(
        parse(&format!(r#"{{"question":[{many}]}}"#)).err(),
        Some(Errno::E2BIG)
    );
    for invalid in [
        r#"{"question":1}"#,
        r#"{"question":[1]}"#,
        r#"{"question":[{}]}"#,
        r#"{"question":[{"key":{"type":1}}]}"#,
        r#"{"question":[{"key":{"type":1,"name":"a..b"}}]}"#,
    ] {
        assert!(parse(invalid).is_err(), "{invalid}");
    }
}

#[test]
fn reply() {
    let mut answer = dns_answer_new(1);
    assert_eq!(dns_answer_to_json(&answer).unwrap().to_string(), "[]");
    let rr = dns_resource_record_new_full(
        DNS_CLASS_IN,
        DNS_TYPE_A,
        "foo",
        DnsRData::A(Ipv4Addr::new(10, 0, 0, 1)),
    );
    dns_answer_add(&mut answer, &rr, 1, DnsAnswerFlags::empty(), None).unwrap();
    assert_eq!(
        dns_answer_to_json(&answer).unwrap().to_string(),
        "[{\"rr\":{\"key\":{\"class\":1,\"type\":1,\"name\":\"foo\"},\"address\":[10,0,0,1]},\
         \"raw\":\"A2ZvbwAAAQABAAAAAAAECgAAAQ==\"}]"
    );
}
