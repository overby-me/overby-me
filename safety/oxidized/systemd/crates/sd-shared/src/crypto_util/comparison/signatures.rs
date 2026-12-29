use super::keys::{to_library, to_rust};
use super::*;
use crate::crypto_util::{NID_SECP384R1, NID_SECP521R1, NID_X9_62_PRIME256V1};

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
    for _ in 0..3 {
        let key =
            sd_crypto::eddsa::EdPrivateKey::generate(sd_crypto::eddsa::EdCurve::Ed448).unwrap();
        let pem = sd_crypto::key::PrivateKey::Ed(key).to_pem().unwrap();
        keys.push((
            "Ed448".to_owned(),
            library::Pkey::from_pem(&pem).unwrap().unwrap(),
        ));
    }
    let mut count = Count::default();
    for (kind, l) in &keys {
        let r = to_rust(l);
        for i in 0..rounds(160) {
            let digest =
                (!kind.starts_with("Ed") && i % 9 != 0).then(|| DIGESTS[i % DIGESTS.len()]);
            let data = random.up_to(300);
            let by_library = library::digest_and_sign(digest, l, &data).unwrap();
            let by_rust = rust::digest_and_sign(digest, &r, &data).unwrap();
            if !kind.starts_with("curve") {
                assert_eq!(by_library, by_rust, "{kind} {digest:?}");
            }
            for s in [by_library, by_rust] {
                for (s, data, right) in [
                    (s.clone(), data.clone(), Some(true)),
                    (random.damage(&s), data.clone(), None),
                    (random.damage(&s), data.clone(), None),
                    (s, random.damage(&data), Some(false)),
                ] {
                    let lv = library::digest_verify(digest, l, &s, &data);
                    let rv = rust::digest_verify(digest, &r, &s, &data);
                    assert!(
                        right.is_none_or(|right| rv == Ok(right)),
                        "{kind} {digest:?}"
                    );
                    count.same(&lv, &rv, (kind, digest, sd_basic::hexdecoct::hexmem(&s)));
                }
            }
        }
    }
    count.print("signatures");

    // What does not go together
    let ed25519 = library::Pkey::generate_ed25519().unwrap();
    let r = to_rust(&ed25519);
    println!(
        "Ed25519 with a digest: library {:?}, rust {:?}",
        library::digest_and_sign(Some("SHA256"), &ed25519, b"x"),
        rust::digest_and_sign(Some("SHA256"), &r, b"x")
    );
}
