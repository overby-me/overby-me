//! What libfido2 has recorded of real tokens, for its fuzzers and for `regress/`: `$LIBFIDO2_TESTS` is the directory of its sources. Our own
//! token is made after the same specification as our client, these are not.

use std::collections::BTreeMap;

use super::*;

/// Says the same whatever it is asked, but for the number that the first answer has to repeat.
struct Recorded {
    data: Vec<u8>,
    is_new: bool,
}

impl Recorded {
    fn new(parts: &[&[u8]]) -> Self {
        Self {
            data: parts.concat(),
            is_new: true,
        }
    }
}

impl Transport for Recorded {
    fn read(&mut self, report: &mut [u8]) -> Option<()> {
        if self.data.len() < report.len() {
            return None;
        }
        let rest = self.data.split_off(report.len());
        report.copy_from_slice(&std::mem::replace(&mut self.data, rest));
        Some(())
    }

    fn write(&mut self, report: &[u8]) -> Option<()> {
        if std::mem::take(&mut self.is_new) && self.data.len() >= 15 {
            self.data[7..15].copy_from_slice(&report[8..16]);
        }
        Some(())
    }
}

/// The bytes after each `#define NAME` or `NAME[...] = {` of a file in C
fn recordings(file: &str) -> BTreeMap<String, Vec<u8>> {
    let directory = std::env::var("LIBFIDO2_TESTS").expect("$LIBFIDO2_TESTS is not set");
    let text = std::fs::read_to_string(format!("{directory}/{file}")).unwrap();
    let mut all = BTreeMap::new();
    let mut name = String::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("#define ") {
            rest.split_whitespace()
                .next()
                .unwrap()
                .clone_into(&mut name);
        } else if let Some((start, _)) = line.split_once('[').filter(|_| line.ends_with('{')) {
            start
                .split_whitespace()
                .last()
                .unwrap_or_default()
                .clone_into(&mut name);
        } else if line.trim_start().starts_with("0x") {
            let bytes = line
                .split([',', '\\'])
                .filter_map(|b| b.trim().strip_prefix("0x"));
            let bytes = bytes.map(|b| u8::from_str_radix(b, 16).unwrap());
            all.entry(name.clone())
                .or_insert_with(Vec::new)
                .extend(bytes);
        }
    }
    all
}

/// By libfido2 and by us. What was encrypted for somebody else decrypts to anything.
fn both(parts: &[&[u8]], operations: &[Operation]) -> [Conversation; 2] {
    // systemd asks libfido2 for what a token can do, which asks the token again. That is the second part.
    let info = parts.get(1..2).unwrap_or_default();
    let (first, rest) = parts.split_at(parts.len().min(1));
    let mut theirs = Recorded::new(&[first, info, rest].concat());
    let theirs = library::with_device(&mut theirs, |d| converse(d, operations));
    let ours = Device::at_port(Box::new(Recorded::new(parts)));
    let mut both = [theirs, converse(ours, operations)];
    for (_, outcomes) in &mut both {
        for o in outcomes {
            if let Outcome::Assertion(Ok(Some(s))) = o {
                s.fill(0);
            }
        }
    }
    both
}

fn make(rp_id: &str) -> Operation {
    Operation::MakeCredential(MakeCredential {
        rp_id: rp_id.into(),
        rp_name: "sweet home localhost".into(),
        user_id: vec![7; 32],
        user_name: "somebody".into(),
        user_display_name: None,
        user_icon: None,
        algorithm: Algorithm::Es256,
        hmac_secret: false,
        protection: None,
        rk: None,
        uv: None,
        pin: None,
    })
}

fn get(salt: Option<usize>, pin: Option<&str>) -> Operation {
    Operation::GetAssertion(GetAssertion {
        rp_id: "localhost".into(),
        credential_id: vec![2; 64],
        salt: salt.map(|n| vec![1; n]),
        up: Some(true),
        uv: None,
        pin: pin.map(str::to_owned),
    })
}

/// `short_coord()`, `full_coord()`, `valid_curve()` and `invalid_curve()` in `regress/es256.c`: keys that a token could have, two of which
/// have a coordinate that begins with 0, and one on another curve of the same size
#[test]
fn es256() {
    use crate::rust::{Coordinates, Protocol, SharedSecret};
    use crate::rust::{Item, Value};

    let keys = [
        (
            "AAeeHTZj4LEbt7Czs+u5gEZJfnGE6Z+YLe4AYu7SoGY7IH/2jKifsA7w+lkURL4DL63oEjd3f8foH9bX4eaVug==",
            true,
        ),
        (
            "L8CWUP1r0tpJ5QmkzLc69O74C/Ti83hTiys/JFNVkp0ArW3pKt5jNRrgWSZYE4S/D3AMtpqifFXz/FLCzJqojQ==",
            true,
        ),
        (
            "Owiq14c80b7C1Jzsx5w1zMvk2GgW5kfGMOKXjwF/U+51ZfBDKehs3ivdeXAJBkxIh7E3iA32s+HyNqk+ntl9fg==",
            true,
        ),
        (
            "U1y8c0Jg9FGr3vYChpEo9c4dpkijriYMQzU/DeskC89hZjLNH1Sj8ra2MsBlVGGJTNPCZSyx8Jo7ERapxdN7UQ==",
            false,
        ),
    ];
    for (key, good) in keys {
        let key = sd_basic::hexdecoct::unbase64mem(key).unwrap();
        let (x, y) = key.split_at(32);
        let mut cbor = Vec::new();
        Value::map([(-2, Some(x.into())), (-3, Some(y.into()))]).encode(&mut cbor);
        let key = Coordinates::parse(Item::parse(&cbor).unwrap().0).unwrap();
        for protocol in [Protocol::One, Protocol::Two] {
            assert_eq!(SharedSecret::agree(protocol, &key).is_ok(), good);
        }
    }
}

/// `open_iff_ok()`, `reopen()`, `is_fido2()` in `regress/dev.c`, `makecred()` and `entattest()` in `regress/cred.c`
#[test]
#[ignore = "needs $LIBFIDO2_TESTS and libfido2"]
fn regress() {
    let wire = recordings("fuzz/wiredata_fido2.h");
    let cred = recordings("regress/cred.c");
    let (init, info) = (
        &wire["WIREDATA_CTAP_INIT"][..],
        &wire["WIREDATA_CTAP_CBOR_INFO"][..],
    );
    let run = |parts: &[&[u8]], operations: &[Operation]| {
        let [theirs, ours] = both(parts, operations);
        assert_eq!(ours, theirs);
        ours
    };

    assert_eq!(run(&[], &[]).0, Err(Error::RX));
    for _ in 0..2 {
        let (Ok(Some(i)), _) = run(&[init, info], &[]) else {
            panic!("it has CTAP2");
        };
        assert!(i.extensions.iter().any(|e| e == "hmac-secret"));
        assert!(i.options.iter().any(|(name, _)| name == "clientPin"));
    }
    assert_eq!(run(&[init], &[]).0, Ok(None));

    let made = &cred["REGRESS_WIREDATA_MAKECRED"];
    let (_, outcomes) = run(&[init, info, made], &[make("localhost")]);
    assert_eq!(outcomes, [Outcome::Credential(Ok(cred["id"].clone()))]);
    let made = &cred["REGRESS_WIREDATA_MAKECRED_ENTATTEST"];
    let (_, outcomes) = run(&[init, info, made], &[make("ep.fidoalliance.co.nz")]);
    assert!(matches!(&outcomes[..], [Outcome::Credential(Ok(id))] if !id.is_empty()));
}

/// Every answer to every question, as it is and damaged
#[test]
#[ignore = "needs $LIBFIDO2_TESTS and libfido2"]
fn recorded_answers() {
    let mut wire = recordings("fuzz/wiredata_fido2.h");
    wire.extend(recordings("fuzz/wiredata_u2f.h"));
    wire.extend(recordings("regress/cred.c"));
    wire.retain(|name, data| name.contains("WIREDATA") && data.len() % 64 == 0);
    let of = |name: &str| wire[&format!("WIREDATA_CTAP_{name}")].clone();
    let (init, info) = (of("INIT"), of("CBOR_INFO"));
    let (key, token) = (of("CBOR_AUTHKEY"), of("CBOR_PINTOKEN"));
    // The question, and what comes before the answer to it
    let questions: [(Operation, &[&[u8]]); 6] = [
        (Operation::Retries, &[]),
        (make("localhost"), &[]),
        (get(None, None), &[]),
        (get(Some(32), None), &[&key]),
        (get(Some(64), None), &[&key]),
        (get(None, Some("1234")), &[&key, &token]),
    ];
    let number = |name: &str, default| std::env::var(name).map_or(default, |s| s.parse().unwrap());
    let mut r = Random(number("SEED", 1) ^ 0x9e37_79b9_7f4a_7c15);
    let (mut n, mut good) = (0, 0);
    for (name, answer) in &wire {
        for (question, before) in &questions {
            for round in 0..number("N", 50) {
                let mut parts = vec![init.clone(), info.clone()];
                parts.extend(before.iter().map(|b| b.to_vec()));
                parts.push(answer.clone());
                if round > 0 {
                    // The channel and the length would mostly end it at once.
                    let i = r.below(parts.len());
                    let from = if r.one_in(5) { 0 } else { 8 };
                    let at = from + r.below(parts[i].len() - from);
                    parts[i][at] = r.pick(&[r.0 as u8, 0, 0x40, 0x58, 0xa1, 0xff]);
                }
                let parts: Vec<_> = parts.iter().map(|p| &p[..]).collect();
                let [theirs, ours] = both(&parts, std::slice::from_ref(question));
                n += 1;
                good += usize::from(matches!(
                    ours.1[..],
                    [Outcome::Credential(Ok(_))
                        | Outcome::Assertion(Ok(_))
                        | Outcome::Retries(Ok(_))]
                ));
                assert_eq!(ours, theirs, "{name}, round {round}, {question:?}");
            }
        }
    }
    println!(
        "{} recordings, {n} conversations, {good} with a result",
        wire.len()
    );
    assert_eq!(wire.len(), 20);
    assert!(good > n / 50);
}
