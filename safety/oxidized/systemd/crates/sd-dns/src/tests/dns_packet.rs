use std::path::Path;

use super::*;
use crate::dns_answer::{
    dns_answer_contains, dns_answer_match_key, dns_answer_size, dns_answer_to_json,
};
use crate::dns_question::{dns_question_contains_key, dns_question_size};
use sd_basic::hexdecoct::unbase64mem;
use sd_basic::terminal_util::columns;
use sd_varlink::json::{self, Value};

#[path = "dns_packet_append.rs"]
mod append;
#[path = "dns_packet_extract.rs"]
mod extract;
#[path = "dns_packet_mutate.rs"]
mod mutate;

const BIT_QR: u8 = 1 << 7;
const BIT_AA: u8 = 1 << 2;
const BIT_TC: u8 = 1 << 1;
const BIT_RD: u8 = 1 << 0;

const BIT_RA: u8 = 1 << 7;
const BIT_AD: u8 = 1 << 5;
const BIT_CD: u8 = 1 << 4;

fn packet_from(protocol: DnsProtocol, rows: &[&[u8]]) -> DnsPacket {
    let mut packet = dns_packet_new(protocol, 0, DNS_PACKET_SIZE_MAX).unwrap();
    dns_packet_truncate(&mut packet, 0);
    dns_packet_append_blob(&mut packet, &rows.concat()).unwrap();
    packet
}

fn check_data(packet: &DnsPacket, rows: &[&[u8]]) {
    assert_eq!(packet.data(), rows.concat());
}

fn rr(class: u16, type_: u16, name: &str, ttl: u32, rdata: DnsRData) -> Rc<DnsResourceRecord> {
    let rr = DnsResourceRecord::new(dns_resource_key_new(class, type_, name), rdata);
    rr.ttl.set(ttl);
    Rc::new(rr)
}

fn svcb_param(key: u16, value: &[u8]) -> DnsSvcParam {
    DnsSvcParam {
        key,
        value: value.to_vec(),
    }
}

fn check_answer_contains(packet: &DnsPacket, rr: &DnsResourceRecord, flags: DnsAnswerFlags) {
    let answer = packet.answer();
    assert!(dns_answer_contains(&answer, rr));
    assert_eq!(dns_answer_match_key(&answer, &rr.key), Ok(Some(flags)));
}

/// The files of upstream's `test/NAME` and `test/fuzz/NAME`, with their names.
fn data_files(name: &str) -> Vec<(String, Vec<u8>)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/tests/data")
        .join(name);
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            let name = e.file_name().into_string().unwrap();
            (name, std::fs::read(e.path()).unwrap())
        })
        .collect();
    files.sort();
    files
}

/// Records one after the other, each with its size before it.
fn records_of_file(data: &[u8]) -> Vec<&[u8]> {
    let mut records = Vec::new();
    let mut rest = data;
    while !rest.is_empty() {
        let (size, data) = rest.split_first_chunk().unwrap();
        let (record, data) = data.split_at(u64::from_le_bytes(*size) as usize);
        records.push(record);
        rest = data;
    }
    records
}

fn read_record(data: &[u8]) -> Result<Rc<DnsResourceRecord>> {
    let mut p = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX)?;
    dns_packet_append_blob(&mut p, data)?;
    dns_packet_read_rr(&p).map(|(rr, _)| rr)
}

fn verify_rr_copy(rr: &DnsResourceRecord) {
    let copy = rr.clone();
    assert_eq!(dns_resource_record_equal(&copy, rr), Ok(true));
    assert_eq!(copy.to_string(), rr.to_string());
}

fn hash(rr: &DnsResourceRecord) -> u64 {
    let mut state = std::hash::DefaultHasher::new();
    rr.hash(&mut state);
    state.finish()
}

/// Upstream's test-dns-packet.c. The texts are what its program prints.
#[test]
fn packet_from_file() {
    if columns() != 80 {
        eprintln!("skipped: the texts are for a terminal of 80 columns");
        return;
    }
    let files = data_files("test-resolve");
    let mut n = 0;
    for (name, data) in &files {
        let Some(stem) = name.strip_suffix(".pkts") else {
            continue;
        };
        let text = files
            .iter()
            .find(|(t, _)| t.strip_suffix(".txt") == Some(stem));
        let mut text = str::from_utf8(&text.unwrap().1).unwrap();
        n += 1;

        for record in records_of_file(data) {
            let rr = read_record(record).unwrap();
            verify_rr_copy(&rr);

            let s = rr.to_string();
            text = text
                .strip_prefix(&s)
                .and_then(|t| t.strip_prefix('\n'))
                .unwrap_or_else(|| panic!("{name}: {s}\n{text}"));
            let hash1 = hash(&rr);

            for canonical in [false, true] {
                let wire_format = dns_resource_record_to_wire_format(&rr, canonical).unwrap();
                let rr2 = read_record(&wire_format.data).unwrap();
                verify_rr_copy(&rr2);
                assert_eq!(rr2, rr);
                assert_eq!(rr2.to_string().to_lowercase(), s.to_lowercase());
                assert_eq!(hash(&rr2), hash1);
            }
        }
        assert_eq!(text, "", "{name}");
    }
    assert_eq!(n, 16);
}

#[test]
fn dns_resource_record_get_cname_target() {
    let get = |name: &str, rr: &DnsResourceRecord| {
        crate::dns_rr::dns_resource_record_get_cname_target(
            &DnsResourceKey::new(DNS_CLASS_IN, DNS_TYPE_A, name),
            rr,
        )
    };
    let redirect = |type_| {
        rr(
            DNS_CLASS_IN,
            type_,
            "quux.foobar",
            0,
            DnsRData::Ptr("wuff.wuff".into()),
        )
    };
    let (cname, dname) = (redirect(DNS_TYPE_CNAME), redirect(DNS_TYPE_DNAME));

    for name in ["waldo", "foobar", "quux", "", "."] {
        assert_eq!(get(name, &cname), Err(Errno::EUNATCH), "{name}");
        assert_eq!(get(name, &dname), Err(Errno::EUNATCH), "{name}");
    }
    assert_eq!(get("nope.quux.foobar", &cname), Err(Errno::EUNATCH));
    assert_eq!(get("quux.foobar", &cname).as_deref(), Ok("wuff.wuff"));
    assert_eq!(
        get("yupp.quux.foobar", &dname).as_deref(),
        Ok("yupp.wuff.wuff")
    );
}

/// Of upstream's test-resolved-packet.c, as the next one.
#[test]
fn packet_new() {
    let mut i = 0;
    while i <= DNS_PACKET_SIZE_MAX {
        let p = dns_packet_new(DnsProtocol::Dns, i, DNS_PACKET_SIZE_MAX).unwrap();
        assert!(p.data.capacity() >= i);
        if i > DNS_PACKET_SIZE_START + 10 && i < DNS_PACKET_SIZE_MAX - 10 {
            i = (i * 2).min(DNS_PACKET_SIZE_MAX - 10);
        }
        i += 1;
    }
    assert_eq!(
        dns_packet_new(
            DnsProtocol::Dns,
            DNS_PACKET_SIZE_MAX + 1,
            DNS_PACKET_SIZE_MAX
        )
        .err(),
        Some(Errno::EFBIG)
    );
}

#[test]
fn naptr() {
    const TWILIO_REPLY: &str = "\
        Sq+BgAABAAkAAAABBnR3aWxpbwNjb20AACMAAcAMACMAAQAABwgAMgAUAAoBUwdTSVArRDJUAARf\
        c2lwBF90Y3AEcHN0bgdpZTEtdG54BnR3aWxpbwNjb20AwAwAIwABAAAHCAAyAAoACgFTB1NJUCtE\
        MlUABF9zaXAEX3VkcARwc3RuB3VzMi10bngGdHdpbGlvA2NvbQDADAAjAAEAAAcIADQAFAAKAVMI\
        U0lQUytEMlQABV9zaXBzBF90Y3AEcHN0bgd1czEtdG54BnR3aWxpbwNjb20AwAwAIwABAAAHCAAy\
        AAoACgFTB1NJUCtEMlUABF9zaXAEX3VkcARwc3RuB2llMS10bngGdHdpbGlvA2NvbQDADAAjAAEA\
        AAcIADIAFAAKAVMHU0lQK0QyVAAEX3NpcARfdGNwBHBzdG4HdXMyLXRueAZ0d2lsaW8DY29tAMAM\
        ACMAAQAABwgANAAUAAoBUwhTSVBTK0QyVAAFX3NpcHMEX3RjcARwc3RuB3VzMi10bngGdHdpbGlv\
        A2NvbQDADAAjAAEAAAcIADQAFAAKAVMIU0lQUytEMlQABV9zaXBzBF90Y3AEcHN0bgdpZTEtdG54\
        BnR3aWxpbwNjb20AwAwAIwABAAAHCAAyAAoACgFTB1NJUCtEMlUABF9zaXAEX3VkcARwc3RuB3Vz\
        MS10bngGdHdpbGlvA2NvbQDADAAjAAEAAAcIADIAFAAKAVMHU0lQK0QyVAAEX3NpcARfdGNwBHBz\
        dG4HdXMxLXRueAZ0d2lsaW8DY29tAAAAKQIAAAAAAAAA";
    // Order, service, and the replacement without its end.
    const RECORDS: [(u16, &str, &str); 9] = [
        (20, "SIP+D2T", "_sip._tcp.pstn.ie1-tnx"),
        (10, "SIP+D2U", "_sip._udp.pstn.us2-tnx"),
        (20, "SIPS+D2T", "_sips._tcp.pstn.us1-tnx"),
        (10, "SIP+D2U", "_sip._udp.pstn.ie1-tnx"),
        (20, "SIP+D2T", "_sip._tcp.pstn.us2-tnx"),
        (20, "SIPS+D2T", "_sips._tcp.pstn.us2-tnx"),
        (20, "SIPS+D2T", "_sips._tcp.pstn.ie1-tnx"),
        (10, "SIP+D2U", "_sip._udp.pstn.us1-tnx"),
        (20, "SIP+D2T", "_sip._tcp.pstn.us1-tnx"),
    ];

    let p = dns_packet_new_from_data(DnsProtocol::Dns, unbase64mem(TWILIO_REPLY).unwrap()).unwrap();
    dns_packet_extract(&p).unwrap();
    let answer = p.answer();
    assert_eq!(answer.len(), RECORDS.len());

    for (i, (order, services, replacement)) in answer.iter().zip(RECORDS) {
        assert_eq!(
            i.rr.to_string(),
            format!("{order} 10 \"S\" \"{services}\" \"\" {replacement}.twilio.com.")
        );
        let expect = json::parse(
            format!(
                r#"{{ "key" : {{ "class" : 1, "type" : 35, "name" : "twilio.com" }},
                      "order" : {order}, "preference" : 10, "naptrFlags" : "S", "services" : "{services}",
                      "regexp" : "", "replacement" : "{replacement}.twilio.com" }}"#
            ),
            json::ParseFlags::empty(),
        )
        .unwrap();
        assert!(json::equal(&dns_resource_record_to_json(&i.rr), &expect));
    }
}

/// LOC looks at the first byte even if there is none, so that without data it is only valid if something follows.
fn is_readable_again(rr: &DnsResourceRecord) -> bool {
    !rr.unparsable || rr.generic() != Some(&[])
}

/// Does all that can be done with a record.
fn use_record(rr: &DnsResourceRecord) {
    verify_rr_copy(rr);
    json::format(&dns_resource_record_to_json(rr), json::FormatFlags::PRETTY).unwrap();

    for canonical in [false, true] {
        let wire_format = dns_resource_record_to_wire_format(rr, canonical).unwrap();
        if is_readable_again(rr) {
            let rr2 = dns_resource_record_new_from_raw(&wire_format.data).unwrap();
            assert_eq!(&*rr2, rr);
        }
    }
}

/// The harness of upstream'"'"'s fuzz-resource-record.c. All of them are valid, and test-dns-packet prints texts of these lengths
/// which begin like that.
#[test]
fn resource_records_of_the_fuzzer() {
    const TEXTS: [(&str, usize, &str); 6] = [
        ("just-slash", 15, ". IN NSEC  (  )"),
        (
            "oss-fuzz-54059",
            43,
            ". CLASS8224 CAA 32  \"\"\n        -- Flags: 32",
        ),
        ("oss-fuzz-54065", 22, ". CLASS8224 OPENPGPKEY"),
        ("oss-fuzz-54080", 67933, ". CLASS TXT \"\" \"\" \"\" "),
        (
            "oss-fuzz-54090",
            2696,
            ". CLASS1024 NSEC3 0 0 555 - 04 ( MB TYPE2048 TYPE2049 TYPE2051 ",
        ),
        ("ub-zero-length-rdata", 20, ". CLASS3072 URI \\# 0"),
    ];
    let files = data_files("fuzz-resource-record");
    assert_eq!(files.len(), TEXTS.len());
    for ((name, data), (expect_name, length, start)) in files.iter().zip(TEXTS) {
        let rr = dns_resource_record_new_from_raw(data).unwrap();
        use_record(&rr);
        let s = rr.to_string();
        assert!(s.starts_with(start), "{name}: {s}");
        assert_eq!((name.as_str(), s.len()), (expect_name, length));
    }
}

/// Upstream's fuzz-dns-packet.c, and more.
pub(super) fn dns_packet(data: &[u8]) {
    let mut data = data.to_vec();
    data.resize(data.len().max(DNS_PACKET_HEADER_SIZE), 0);
    let p = dns_packet_new_from_data(DnsProtocol::Dns, data).unwrap();
    if dns_packet_extract(&p).is_ok() {
        p.answer().iter().for_each(|i| use_record(&i.rr));
        assert!(matches!(
            dns_answer_to_json(&p.answer()),
            Ok(Value::Array(_))
        ));
    }
}

#[test]
fn packets_of_the_fuzzer() {
    let files = data_files("fuzz-dns-packet");
    files.iter().for_each(|(_, data)| dns_packet(data));
    assert_eq!(files.len(), 5);
}

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_resource_record() {
    sd_basic::log::fuzz_setup_logging();
    let files = data_files("test-resolve")
        .into_iter()
        .filter(|(name, _)| name.ends_with(".pkts"));
    fuzz_harness::Target::new("fuzz-resource-record")
        .seeds(files.flat_map(|(_, data)| {
            records_of_file(&data)
                .into_iter()
                .map(<[u8]>::to_vec)
                .collect::<Vec<_>>()
        }))
        .run(|data| {
            if let Ok(rr) = dns_resource_record_new_from_raw(data) {
                use_record(&rr);
                let _ = rr.to_string();
            }
        });
}
