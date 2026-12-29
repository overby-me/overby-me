use sd_basic::hexdecoct::unhexmem;

use super::*;

fn decode_bytes(d: &mut Decoder, data: &[u8]) -> Option<Vec<Header>> {
    let mut l = Vec::new();
    let r = d.decode(data, |h| -> Result<(), ()> {
        l.push(h);
        Ok(())
    });
    r?.ok().map(|()| l)
}

fn decode(d: &mut Decoder, hex: &str) -> Option<Vec<(String, String)>> {
    let text = |b: Vec<u8>| String::from_utf8(b).unwrap();
    let l = decode_bytes(d, &unhexmem(hex).unwrap())?;
    Some(l.into_iter().map(|(n, v)| (text(n), text(v))).collect())
}

fn headers(l: &[(&str, &str)]) -> Option<Vec<(String, String)>> {
    let own = |(n, v): &(&str, &str)| ((*n).to_owned(), (*v).to_owned());
    Some(l.iter().map(own).collect())
}

/// C.4 of the RFC: requests with Huffman codes, one after the other on the same connection.
#[test]
fn requests_of_the_rfc() {
    let d = &mut Decoder::default();
    let base = [
        (":method", "GET"),
        (":scheme", "http"),
        (":path", "/"),
        (":authority", "www.example.com"),
    ];
    let first = decode(d, "828684418cf1e3c2e5f23a6ba0ab90f4ff");
    assert_eq!(first, headers(&base));
    let second = [&base[..], &[("cache-control", "no-cache")]].concat();
    assert_eq!(decode(d, "828684be5886a8eb10649cbf"), headers(&second));
    let third = [
        (":method", "GET"),
        (":scheme", "https"),
        (":path", "/index.html"),
        (":authority", "www.example.com"),
        ("custom-key", "custom-value"),
    ];
    let hex = "828785bf408825a849e95ba97d7f8925a849e95bb8e8b4bf";
    assert_eq!(decode(d, hex), headers(&third));
    assert_eq!(d.size, 164);
}

/// C.6: responses that do not all fit into a table of 256 bytes.
#[test]
fn responses_of_the_rfc() {
    let d = &mut Decoder {
        limit: Some(256),
        ..Default::default()
    };
    let response = |status, date| {
        [
            (":status", status),
            ("cache-control", "private"),
            ("date", date),
            ("location", "https://www.example.com"),
        ]
    };
    let hex = "488264025885aec3771a4b6196d07abe941054d444a8200595040b8166e082a62d1bff6e919d29ad171863c78f0b97c8e9ae82ae43d3";
    assert_eq!(
        decode(d, hex),
        headers(&response("302", "Mon, 21 Oct 2013 20:13:21 GMT"))
    );
    assert_eq!(
        decode(d, "4883640effc1c0bf"),
        headers(&response("307", "Mon, 21 Oct 2013 20:13:21 GMT"))
    );
    let hex = "88c16196d07abe941054d444a8200595040b8166e084a62d1bffc05a839bd9ab77ad94e7821dd7f2e6c7b335dfdfcd5b3960d5af27087f3672c1ab270fb5291f9587316065c003ed4ee5b1063d5007";
    let third = [
        (":status", "200"),
        ("cache-control", "private"),
        ("date", "Mon, 21 Oct 2013 20:13:22 GMT"),
        ("location", "https://www.example.com"),
        ("content-encoding", "gzip"),
        (
            "set-cookie",
            "foo=ASDJKHQKBZXOQWEOPIUAXQWEOIU; max-age=3600; version=1",
        ),
    ];
    assert_eq!(decode(d, hex), headers(&third));
    assert_eq!((d.size, d.dynamic.len()), (215, 3));
}

#[test]
fn nonsense() {
    let refused = |hex| assert_eq!(decode(&mut Decoder::default(), hex), None, "{hex}");
    // Number 0, one that is not there, and one that does not end.
    refused("80");
    refused("be");
    refused("ffffffffffff7f");
    // Strings that are longer than what is left, or whose padding is not one.
    refused("00016105");
    refused("000161ff");
    refused("0001618118");
    refused("00016184ffffffff");
    // The table gets another size only at the beginning, and not a larger one.
    assert_eq!(
        decode(&mut Decoder::default(), "203fe11f82").map(|l| l.len()),
        Some(1)
    );
    refused("8220");
    refused("3fe21f");

    // A few bytes can become many, which can be refused at any time.
    let mut d = Decoder::default();
    let mut n = 0;
    let r = d.decode(&[0x82; 100], |_| {
        n += 1;
        if n < 5 { Ok(()) } else { Err("enough") }
    });
    assert_eq!((r, n), (Some(Err("enough")), 5));
}

#[test]
fn there_and_back() {
    let long = "x".repeat(300);
    let l = [
        (":method", "POST"),
        (":path", "/upload"),
        ("user-agent", "systemd"),
        ("authorization", "Basic x"),
        ("x-long", long.as_str()),
        ("empty", ""),
    ];
    let mut out = Vec::new();
    for (n, v) in l {
        encode(&mut out, n, v);
    }
    assert!(out.starts_with(b"\x83\x04\x07/upload"));
    let mut d = Decoder::default();
    let own = |b: &[u8]| String::from_utf8(b.to_vec()).unwrap();
    let got: Vec<_> = decode_bytes(&mut d, &out).unwrap();
    let got: Vec<_> = got.iter().map(|(n, v)| (own(n), own(v))).collect();
    assert_eq!(Some(got), headers(&l));
    assert_eq!(d.size, 0);
}

/// Two blocks of a connection. A few bytes can stand for many, so that somebody has to stop it.
#[test]
#[ignore = "takes long"]
fn fuzz_hpack() {
    let seeds = [
        "828684418cf1e3c2e5f23a6ba0ab90f4ff828684be5886a8eb10649cbf",
        "828785bf408825a849e95ba97d7f8925a849e95bb8e8b4bf3f11be",
    ];
    fuzz_harness::Target::without_corpus("fuzz-hpack")
        .seeds(seeds.map(|hex| unhexmem(hex).unwrap()))
        .run(|data| {
            let mut d = Decoder::default();
            let (first, second) = data.split_at(data.len() / 2);
            for block in [first, second] {
                let mut left = 1usize << 20;
                let _ = d.decode(block, |(name, value)| {
                    left = left.checked_sub(name.len() + value.len()).ok_or(())?;
                    Ok::<(), ()>(())
                });
                assert!(d.size <= TABLE_SIZE);
            }
        });
}
