use sd_pkcs11::{CK_INFO, CK_SLOT_INFO, CK_TOKEN_INFO, CK_VERSION, Error, For, Uri, UriError};

use crate::library::{CUri, strerror};
use crate::random::{Random, number_of_cases, one_at_a_time};

fn random_text<const N: usize>(r: &mut Random) -> [u8; N] {
    let mut t = [b' '; N];
    match r.below(8) {
        0 => t = [0; N],
        1 => {}
        2 => t = std::array::from_fn(|_| r.below(256) as u8),
        _ => {
            let n = r.below(N + 1);
            t[..n].fill_with(|| r.pick(b"aB1 .-_/%;&=\0\xe4"));
        }
    }
    t
}

fn random_version(r: &mut Random) -> CK_VERSION {
    CK_VERSION {
        major: r.pick(&[0, 1, 2, 254, 255]),
        minor: r.pick(&[0, 1, 40, 254, 255]),
    }
}

fn random_token(r: &mut Random) -> CK_TOKEN_INFO {
    // SAFETY: the structure is plain data.
    let mut t = unsafe { std::mem::zeroed::<CK_TOKEN_INFO>() };
    (t.label, t.model) = (random_text(r), random_text(r));
    (t.serialNumber, t.manufacturerID) = (random_text(r), random_text(r));
    t
}

const NAMES: &[&str] = &[
    "id",
    "object",
    "type",
    "object-type",
    "objecttype",
    "token",
    "model",
    "serial",
    "manufacturer",
    "slot-id",
    "slot-description",
    "slot-manufacturer",
    "library-version",
    "library-description",
    "library-manufacturer",
    "pin-source",
    "pin-value",
    "pinfile",
    "module-name",
    "module-path",
    "x-vendor",
    "aaa",
    "zzz",
    "Token",
    "",
    "a b",
    "x\u{e4}",
];

fn random_value(r: &mut Random) -> String {
    match r.below(5) {
        0 => r
            .pick(&[
                "cert",
                "public",
                "private",
                "secretkey",
                "secret-key",
                "data",
                "unknown",
                "1",
                "2.40",
                "255",
                "254.254",
                "1.",
                ".1",
                "0001.2",
                "9223372036854775807",
                "9223372036854775808",
                "99999999999999999999",
                "-1",
                "+1",
                "",
            ])
            .to_owned(),
        1 => "x".repeat(r.below(70)),
        _ => (0..r.below(20))
            .map(|_| {
                r.pick(&[
                    "a", "B", "7", "-", "_", ".", "%20", "%00", "%c3%A4", "%", "%2", "%zz", "=",
                    " ", "\n", "\r", "\t", "\u{b}", "\u{e4}", "/", ":", ",", "%25", "%3b",
                ])
            })
            .collect(),
    }
}

fn random_uri(r: &mut Random) -> String {
    let mut s = r.pick(&["pkcs11:"; 20]).to_owned();
    if r.chance(3) {
        s = r
            .pick(&[
                "PKCS11:",
                "pkcs11",
                "pkcs12:",
                "http:",
                "",
                ":",
                " pkcs\n11 :",
                "pkcs11::",
            ])
            .to_owned();
    }
    let part = |r: &mut Random, s: &mut String, separators: &[&str]| {
        for i in 0..r.below(6) {
            if i > 0 {
                *s += r.pick(separators);
            }
            *s += r.pick(NAMES);
            if !r.chance(3) {
                *s += "=";
            }
            *s += &random_value(r);
        }
    };
    part(r, &mut s, &[";", ";", ";", ";", ";;", "&", "; "]);
    if r.chance(50) {
        s += "?";
        part(r, &mut s, &["&", "&", "&", "&", "&&", ";", "?"]);
    }
    if r.chance(5) {
        s += r.pick(&["&", ";", "?", "=", "%"]);
    }
    s
}

#[test]
#[ignore = "needs libp11-kit"]
fn errors() {
    let _guard = one_at_a_time();
    for rv in (0..0x1000).chain([0x8000_0000, 0x8000_0001, u64::MAX]) {
        assert_eq!(Error(rv).to_string(), strerror(rv), "{rv:#x}");
    }
}

#[test]
#[ignore = "needs libp11-kit"]
fn uris() {
    let _guard = one_at_a_time();
    let (mut good, mut matched) = (0, 0);
    let mut bad = std::collections::BTreeMap::<String, u32>::new();
    let n = number_of_cases(200_000);
    for i in 0..n {
        let r = &mut Random::new(i);
        let s = random_uri(r);
        let bits = r.pick(&[0xffff, 0xffff, 0xffff, 2, 4, 32, 8, 24, 6, 14]);
        let what = For::from_bits_retain(bits);
        let (c, ours) = match (CUri::parse(&s, bits), Uri::parse(&s, what)) {
            (Ok(c), Ok(ours)) => (c, ours),
            (Err(c), Err(ours)) => {
                assert_eq!(ours.to_string(), c, "{i}: {s:?}");
                *bad.entry(c).or_default() += 1;
                continue;
            }
            (c, ours) => panic!("{i}: {s:?} {bits:#x}: {:?}, ours {:?}", c.err(), ours.err()),
        };
        good += 1;
        for bits in [bits, 0xffff] {
            let what = For::from_bits_retain(bits);
            assert_eq!(ours.format(what), c.format(bits), "{i}: {s:?}");
        }
        let attributes: Vec<_> = ours
            .attributes()
            .iter()
            .map(|a| (a.kind, a.value.clone()))
            .collect();
        assert_eq!(attributes, c.attributes(), "{i}: {s:?}");
        // One that has a chance to match: from the URI itself, with one text of another.
        let mut token = random_token(r);
        for value in s.split([';', '?', '&']) {
            let Some((name, value)) = value.split_once('=') else {
                continue;
            };
            let Some(value) = value.as_bytes().first_chunk::<4>().filter(|_| r.chance(90)) else {
                continue;
            };
            let field: &mut [u8] = match name {
                "token" => &mut token.label,
                "model" => &mut token.model,
                "serial" => &mut token.serialNumber,
                "manufacturer" => &mut token.manufacturerID,
                _ => continue,
            };
            field.fill(b' ');
            field[..4].copy_from_slice(value);
        }
        let result = c.matches_token(&token);
        assert_eq!(ours.matches_token(&token), result, "{i}: {s:?}");
        matched += u32::from(result);
    }
    println!("{n} URIs, {good} good ones, {matched} match a token, errors: {bad:?}");
    assert_eq!(bad.len(), 5, "{:?}", UriError::BadScheme);
}

#[test]
#[ignore = "needs libp11-kit"]
fn uris_of_tokens() {
    let _guard = one_at_a_time();
    let n = number_of_cases(100_000);
    let mut matched = 0;
    for i in 0..n {
        let r = &mut Random::new(i);
        let token = random_token(r);
        let info = CK_INFO {
            cryptokiVersion: random_version(r),
            manufacturerID: random_text(r),
            flags: 0,
            libraryDescription: random_text(r),
            libraryVersion: random_version(r),
        };
        let slot = CK_SLOT_INFO {
            slotDescription: random_text(r),
            manufacturerID: random_text(r),
            flags: 0,
            hardwareVersion: random_version(r),
            firmwareVersion: random_version(r),
        };
        let c = CUri::from_infos(&info, &slot, &token);
        let ours = [Uri::from(&info), Uri::from(&slot), Uri::from(&token)];
        for (c, ours) in c.iter().zip(&ours) {
            assert_eq!(ours.to_string(), c.format(0xffff), "{i}");
        }
        // Another token, one text of which is the same
        let mut other = random_token(r);
        if r.chance(70) {
            other = token;
            if r.chance(50) {
                other.serialNumber = random_text(r);
            }
        }
        let result = c[2].matches_token(&other);
        assert_eq!(ours[2].matches_token(&other), result, "{i}");
        matched += u32::from(result);
    }
    println!("{n} modules, slots and tokens, {matched} match another");
}
