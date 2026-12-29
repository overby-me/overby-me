//! Damaged packets: whatever they contain, nothing panics, and what can be read can be written again.

use super::*;

/// xorshift64, so that all runs are the same.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }

    fn mutate(&mut self, data: &mut Vec<u8>) {
        for _ in 0..1 + self.below(4) {
            let at = self.below(data.len());
            match self.below(7) {
                // Interesting bytes more often: roots, pointers and lengths.
                0 => data[at] = [0, 1, 4, 16, 41, 63, 64, 0xC0, 0xFF][self.below(9)],
                1 | 2 => data[at] ^= 1 << self.below(8),
                3 => data[at] = self.next() as u8,
                4 => data.truncate(at.max(DNS_PACKET_HEADER_SIZE)),
                5 => data.insert(at, self.next() as u8),
                _ => {
                    let end = data.len().min(at + 1 + self.below(8));
                    data.drain(at..end);
                    data.resize(data.len().max(DNS_PACKET_HEADER_SIZE), 0);
                }
            }
        }
    }
}

/// Replies with all the records there are in the files, with and without compression, and the corpus of the fuzzer.
fn seeds() -> Vec<Vec<u8>> {
    let mut seeds: Vec<_> = data_files("fuzz-dns-packet")
        .into_iter()
        .map(|(_, data)| data)
        .collect();

    for (name, data) in data_files("test-resolve") {
        if !name.ends_with(".pkts") {
            continue;
        }
        for refuse_compression in [false, true] {
            let mut p = dns_packet_new_query(DnsProtocol::Dns, 0, false).unwrap();
            p.refuse_compression = refuse_compression;
            p.set_flags(p.flags() | 1 << 15);

            let records: Vec<_> = records_of_file(&data)
                .into_iter()
                .map(|r| read_record(r).unwrap())
                .collect();
            dns_packet_append_key(&mut p, &records[0].key, DnsAnswerFlags::empty()).unwrap();
            for rr in &records {
                dns_packet_append_rr(&mut p, rr, DnsAnswerFlags::empty()).unwrap();
            }
            p.set_qdcount(1);
            p.set_ancount(records.len() as u16);
            dns_packet_append_opt(&mut p, 1232, true, false, Some("nsid"), 0).unwrap();
            seeds.push(p.data().to_vec());
        }
    }

    let mut p = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();
    for rr in other_records() {
        dns_packet_append_rr(&mut p, &rr, DnsAnswerFlags::empty()).unwrap();
        p.set_ancount(p.ancount() + 1);
    }
    seeds.push(p.data().to_vec());
    seeds
}

/// Of the types that no file has.
fn other_records() -> Vec<Rc<DnsResourceRecord>> {
    let other = [
        (
            DNS_TYPE_SRV,
            DnsRData::Srv(Srv {
                name: "foo.bar".into(),
                ..Default::default()
            }),
        ),
        (
            DNS_TYPE_HINFO,
            DnsRData::Hinfo(Hinfo {
                cpu: "cpu".into(),
                os: "os".into(),
            }),
        ),
        (
            DNS_TYPE_LOC,
            DnsRData::Loc(Loc {
                size: 0x12,
                horiz_pre: 0x16,
                vert_pre: 0x13,
                ..Default::default()
            }),
        ),
        (
            DNS_TYPE_HTTPS,
            DnsRData::Svcb(Svcb {
                target_name: "svc.example.com".into(),
                params: vec![
                    svcb_param(DNS_SVC_PARAM_KEY_ALPN, b"\x02h2\x02h3"),
                    svcb_param(DNS_SVC_PARAM_KEY_PORT, b"\x01\xbb"),
                    svcb_param(DNS_SVC_PARAM_KEY_IPV4HINT, &[1; 8]),
                    svcb_param(DNS_SVC_PARAM_KEY_IPV6HINT, &[2; 16]),
                ],
                ..Default::default()
            }),
        ),
        (
            DNS_TYPE_NAPTR,
            DnsRData::Naptr(Naptr {
                flags: "S".into(),
                services: "SIP+D2T".into(),
                replacement: "foo.example.com".into(),
                ..Default::default()
            }),
        ),
        (DNS_TYPE_DNAME, DnsRData::Ptr("other.example.com".into())),
    ];
    other
        .into_iter()
        .map(|(type_, rdata)| rr(DNS_CLASS_IN, type_, "example.com", 60, rdata))
        .collect()
}

fn check(p: &mut DnsPacket, max_size: usize) -> bool {
    let _ = dns_packet_validate_query(p);
    let _ = dns_packet_validate_reply(p);
    if dns_packet_extract(p).is_err() {
        assert!(p.question().is_empty() && p.answer().is_null());
        return false;
    }

    let answer = p.answer();
    answer.iter().for_each(|i| use_record(&i.rr));
    if let Some(opt) = p.opt() {
        let start = p.opt_start().unwrap();
        assert!(start + p.opt_size().unwrap() <= p.size());
        let _ = opt.to_string();
    }
    let _ = dns_packet_ede_rcode(p);
    let _ = dns_packet_has_nsid_request(p);
    let _ = dns_packet_rcode(p);

    if !answer.iter().all(|i| is_readable_again(&i.rr)) {
        return true;
    }
    // What was read, written and read again.
    let mut copy = dns_packet_new(p.protocol, 0, DNS_PACKET_SIZE_MAX).unwrap();
    copy.set_flags(p.flags());
    copy.ifindex = p.ifindex;
    dns_packet_append_question(&mut copy, &p.question()).unwrap();
    dns_packet_append_answer(&mut copy, &answer, &mut 0).unwrap();
    copy.set_qdcount(p.question().len() as u16);
    copy.set_ancount(answer.len() as u16);
    dns_packet_extract(&copy).unwrap();
    assert_eq!(copy.question().len(), p.question().len());
    assert!(copy.answer().iter().eq(answer.iter()));

    if dns_packet_truncate_rrs(p, max_size, true).is_ok() {
        assert!(p.size() <= max_size);
        let ifindex = p.ifindex;
        let mut p = dns_packet_dup(p).unwrap();
        p.ifindex = ifindex;
        dns_packet_extract(&p).unwrap();
        assert!(p.answer().iter().all(|i| answer.iter().any(|j| i == j)));
    }
    // Names can point into a TTL, so that this is not without danger for them.
    dns_packet_patch_ttls(p, now(libc::CLOCK_BOOTTIME) - USEC_PER_SEC).unwrap();
    let _ = dns_packet_extract(&dns_packet_dup(p).unwrap());
    true
}

#[test]
fn mutated_packets() {
    let mut random = Random(0x9E37_79B9_7F4A_7C15);
    let seeds = seeds();
    let (mut good, mut bad) = (0, 0);

    for seed in &seeds {
        // The large ones take long.
        for _ in 0..if seed.len() > 10000 { 5 } else { 300 } {
            let mut data = seed.clone();
            data.resize(data.len().max(DNS_PACKET_HEADER_SIZE), 0);
            random.mutate(&mut data);

            let protocol = DnsProtocol::ALL[random.below(DnsProtocol::COUNT)];
            let max_size = random.below(data.len() + 20);
            let mut p = dns_packet_new_from_data(protocol, data).unwrap();
            p.ifindex = random.below(3) as i32;
            if check(&mut p, max_size) {
                good += 1;
            } else {
                bad += 1;
            }
        }
    }
    // Both ways have to be taken often.
    assert!(good > 1000 && bad > 1000, "{good} {bad}");
}

#[test]
fn mutated_records() {
    let mut random = Random(0xD1B5_4A32_D192_ED03);
    let mut good = 0;
    for data in mutated(&mut random, 200) {
        if let Ok(rr) = dns_resource_record_new_from_raw(&data) {
            use_record(&rr);
            good += 1;
        }
    }
    assert!(good > 1000, "{good}");
}

/// Each of the records in the files, `n` times.
fn mutated(random: &mut Random, n: usize) -> Vec<Vec<u8>> {
    let records: Vec<Vec<u8>> = data_files("test-resolve")
        .iter()
        .filter(|(name, _)| name.ends_with(".pkts"))
        .flat_map(|(_, data)| records_of_file(data))
        .map(<[u8]>::to_vec)
        .chain(
            data_files("fuzz-resource-record")
                .into_iter()
                .map(|(_, data)| data),
        )
        .chain(other_records().iter().map(|rr| {
            let wire_format = dns_resource_record_to_wire_format(rr, false).unwrap();
            wire_format.data.clone()
        }))
        .collect();
    let mut mutated = Vec::new();
    for record in records.iter().flat_map(|r| std::iter::repeat_n(r, n)) {
        let mut data = record.clone();
        random.mutate(&mut data);
        mutated.push(data);
    }
    mutated
}

/// `UNIT_TESTS=.../usr/lib/systemd/tests/unit-tests cargo test -- --ignored like_upstream`: compares what is valid, and the
/// text of it, with what the program of upstream says.
#[test]
#[ignore = "needs the compiled unit tests of upstream"]
fn mutated_records_like_upstream() {
    let program = Path::new(&std::env::var_os("UNIT_TESTS").unwrap()).join("test-dns-packet");
    let file = std::env::temp_dir().join(format!("mutated-records-{}.pkts", std::process::id()));
    let run = |records: &[&Vec<u8>]| {
        let mut data = Vec::new();
        for r in records {
            data.extend((r.len() as u64).to_le_bytes());
            data.extend(*r);
        }
        std::fs::write(&file, data).unwrap();
        // It aborts for what is not valid. With 1 as limit nobody looks at the core.
        let output = std::process::Command::new("prlimit")
            .arg("--core=1")
            .args([&program, &file])
            .output()
            .unwrap();
        (output.status.success(), output.stdout)
    };

    let mut records = mutated(&mut Random(0x2545_F491_4F6C_DD1D), 50);
    // The program reads what it has written.
    records.retain(|r| {
        read_record(r).is_ok_and(|rr| is_readable_again(&rr)) || read_record(r).is_err()
    });
    let (valid, invalid): (Vec<_>, Vec<_>) = records.iter().partition(|r| read_record(r).is_ok());

    for valid in valid.chunks(50) {
        let (success, text) = run(valid);
        if !success {
            let refused = valid.iter().find(|r| !run(&[r]).0);
            panic!("{refused:02x?}");
        }
        let mut text = text.as_slice();
        for record in valid {
            let s = read_record(record).unwrap().to_string() + "\n";
            text = text.strip_prefix(s.as_bytes()).unwrap_or_else(|| {
                let text = String::from_utf8_lossy(&text[..text.len().min(s.len() + 50)]);
                panic!("{record:02x?}:\n{s}{text}")
            });
        }
    }
    for record in invalid.iter().step_by(1 + invalid.len() / 500) {
        assert!(!run(&[record]).0, "{record:02x?}");
    }
    println!("{} valid, {} invalid", valid.len(), invalid.len());
    std::fs::remove_file(&file).unwrap();
}

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_dns_packet() {
    sd_basic::log::fuzz_setup_logging();
    fuzz_harness::Target::new("fuzz-dns-packet")
        .max_len(DNS_PACKET_SIZE_MAX)
        .seeds(seeds())
        .run(dns_packet);
}
