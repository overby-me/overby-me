use super::keys::{to_library, to_rust};
use super::*;
use crate::crypto_util::comparison::certificates::openssl;
use crate::crypto_util::{NID_SECP384R1, NID_SECP521R1, NID_X9_62_PRIME256V1, RsaPadding};

const DIGESTS: [&str; 8] = [
    "SHA1", "SHA224", "SHA256", "SHA384", "SHA512", "SHA3-256", "SHA3-384", "SHA3-512",
];

/// Each signs, and both check: the signature, a damaged one, and other data.
#[test]
#[ignore = "needs libcrypto"]
fn signatures() {
    need_library();
    let mut random = Random::new();
    let mut keys = Vec::new();
    for id in [
        713,
        NID_X9_62_PRIME256V1,
        NID_SECP384R1,
        NID_SECP521R1,
        927,
        928,
        931,
        932,
    ] {
        keys.push((format!("curve {id}"), library::ecc_pkey_new(id).unwrap()));
        keys.push((
            format!("curve {id}"),
            to_library(&rust::ecc_pkey_new(id).unwrap()),
        ));
    }
    for _ in 0..3 {
        keys.push((
            "RSA".to_owned(),
            library::Pkey::from_pem(&library::tests::rsa_pkey_new())
                .unwrap()
                .unwrap(),
        ));
        keys.push((
            "Ed25519".to_owned(),
            library::Pkey::generate_ed25519().unwrap(),
        ));
        keys.push((
            "Ed25519".to_owned(),
            to_library(&rust::Pkey::generate_ed25519().unwrap()),
        ));
    }
    // Only one of each, and a small one, since the crate takes long without optimization.
    keys.push(("RSA".to_owned(), library::Pkey::generate_rsa(2048).unwrap()));
    keys.push((
        "RSA".to_owned(),
        to_library(&rust::Pkey::generate_rsa(1024).unwrap()),
    ));
    assert!(rust::Pkey::generate_rsa(1000).is_err());
    for _ in 0..3 {
        let key =
            sd_crypto::eddsa::EdPrivateKey::generate(sd_crypto::eddsa::EdCurve::Ed448).unwrap();
        let pem = sd_crypto::key::PrivateKey::Ed(key).to_pem().unwrap();
        keys.push((
            "Ed448".to_owned(),
            library::Pkey::from_pem(&pem).unwrap().unwrap(),
        ));
    }
    // The mask of one in 8 of these signatures begins one byte later.
    for options in [
        "rsa_keygen_bits:1024",
        "rsa_keygen_bits:1025",
        "rsa_keygen_bits:2048",
    ] {
        let limits = [
            "",
            "rsa_pss_keygen_md:sha256,rsa_pss_keygen_mgf1_md:sha256",
            "rsa_pss_keygen_md:sha512,rsa_pss_keygen_mgf1_md:sha512,rsa_pss_keygen_saltlen:20",
        ];
        for (algorithm, limits) in [
            ("RSA", ""),
            ("RSA-PSS", limits[0]),
            ("RSA-PSS", limits[1]),
            ("RSA-PSS", limits[2]),
        ] {
            let mut args = vec!["genpkey", "-algorithm", algorithm, "-pkeyopt", options];
            for limit in limits.split(',').filter(|l| !l.is_empty()) {
                args.extend(["-pkeyopt", limit]);
            }
            let pem = openssl(&args, b"");
            keys.push((
                format!("{algorithm} {options} {limits}"),
                library::Pkey::from_pem(&pem).unwrap().unwrap(),
            ));
        }
    }
    let mut count = Count::default();
    let mut refused = 0;
    // With PSS the library takes a signature without the zero that it begins with, though RFC 8017 says how long it has to be.
    let mut short = 0;
    for (kind, l) in &keys {
        let r = to_rust(l);
        for i in 0..rounds(160) {
            let digest =
                (!kind.starts_with("Ed") && i % 9 != 0).then(|| DIGESTS[i % DIGESTS.len()]);
            let padding = if kind.starts_with("RSA") && random.next().is_multiple_of(2) {
                RsaPadding::Pss
            } else {
                RsaPadding::Pkcs1
            };
            let data = random.up_to(300);
            let by_library = library::digest_and_sign_full(digest, l, &data, padding);
            let by_rust = rust::digest_and_sign_full(digest, &r, &data, padding);
            let case = (kind, digest, padding);
            let (Ok(by_library), Ok(by_rust)) = (&by_library, &by_rust) else {
                assert_eq!(by_library.is_ok(), by_rust.is_ok(), "{case:?}");
                refused += 1;
                continue;
            };
            let (by_library, by_rust) = (by_library.clone(), by_rust.clone());
            if (kind.starts_with("RSA ") && padding == RsaPadding::Pkcs1) || kind.starts_with("Ed")
            {
                assert_eq!(by_library, by_rust, "{case:?}");
            }
            for whole in [by_library, by_rust] {
                let s = whole.clone();
                let without_zero = s.strip_prefix(&[0]).unwrap_or(&[]).to_vec();
                for (s, data, right) in [
                    (s.clone(), data.clone(), Some(true)),
                    (without_zero, data.clone(), Some(false)),
                    (random.damage(&s), data.clone(), None),
                    (random.damage(&s), data.clone(), None),
                    (s, random.damage(&data), Some(false)),
                ] {
                    let lv = library::digest_verify_full(digest, l, &s, &data, padding);
                    let rv = rust::digest_verify_full(digest, &r, &s, &data, padding);
                    assert!(right.is_none_or(|right| rv == Ok(right)), "{case:?}");
                    if (&lv, &rv) == (&Ok(true), &Ok(false)) && [&[0], &s[..]].concat() == whole {
                        assert!(kind.starts_with("RSA"), "{case:?}");
                        short += 1;
                        continue;
                    }
                    count.same(&lv, &rv, (case, difference(&whole, &s)));
                }
            }
        }
    }
    count.print("signatures");
    println!(
        "  {refused} that both refuse to make, {short} without the first zero, which only the library accepts"
    );

    // What does not go together
    let ed25519 = library::Pkey::generate_ed25519().unwrap();
    let r = to_rust(&ed25519);
    println!(
        "Ed25519 with a digest: library {:?}, rust {:?}",
        library::digest_and_sign(Some("SHA256"), &ed25519, b"x"),
        rust::digest_and_sign(Some("SHA256"), &r, b"x")
    );
}
