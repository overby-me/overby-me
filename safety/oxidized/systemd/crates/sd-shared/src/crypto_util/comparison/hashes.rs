use sd_crypto::digest::Digest;

use super::*;
use crate::crypto_util::Argon2IdParameters;

#[test]
#[ignore = "needs libcrypto"]
fn digests_and_hmac() {
    need_library();
    let mut random = Random::new();
    let (mut digests, mut hmacs) = (Count::default(), Count::default());
    for name in Digest::ALL.iter().flat_map(|d| d.names()) {
        assert_eq!(
            library::openssl_digest_size(name),
            rust::openssl_digest_size(name)
        );
        for size in (0..300).chain([4095, 4096, 100_000]) {
            let data = random.bytes(size);
            let (a, b) = data.split_at(random.below(size + 1));
            let l = library::openssl_digest(name, &data);
            digests.same(&l, &rust::openssl_digest_many(name, &[a, b]), (name, size));
            let mut d = rust::DigestContext::new(name).unwrap();
            for piece in data.chunks(random.below(200) + 1) {
                d.update(piece).unwrap();
            }
            digests.same(&l, &d.finish(), (name, size));

            let key = random.up_to(300);
            let (l, r) = (
                library::openssl_hmac_many(name, &key, &[a, b]),
                rust::openssl_hmac(name, &key, &data),
            );
            hmacs.same(&l, &r, (name, key, size));
        }
    }
    digests.print("digests");
    hmacs.print("HMAC");
}

#[test]
#[ignore = "needs libcrypto"]
fn hkdf_and_pbkdf2() {
    need_library();
    let mut random = Random::new();
    let (mut hkdf, mut pbkdf2) = (Count::default(), Count::default());
    for i in 0..rounds(5000) {
        let digest = random.pick(&Digest::ALL);
        let name = digest.names()[0];
        let key = [random.bytes(1), random.up_to(200)].concat();
        let (salt, info) = (random.up_to(200), random.up_to(200));
        let size = match i % 50 {
            0 => 255 * digest.size(),
            1 => 255 * digest.size() + 1,
            _ => 1 + random.below(300),
        };
        let l = library::kdf_hkdf_derive(name, &key, &salt, &info, size);
        hkdf.same(
            &l,
            &rust::kdf_hkdf_derive(name, &key, &salt, &info, size),
            (name, size),
        );

        let (password, iterations) = (random.up_to(200), random.below(20) as u32);
        let l = library::openssl_pbkdf2_hmac(name, &password, &salt, iterations, size);
        let r = rust::openssl_pbkdf2_hmac(name, &password, &salt, iterations, size);
        pbkdf2.same(&l, &r, (name, password, salt, iterations, size));
    }
    hkdf.print("HKDF");
    pbkdf2.print("PBKDF2");
}

#[test]
#[ignore = "needs libcrypto"]
fn argon2id() {
    need_library();
    let mut random = Random::new();
    let mut count = Count::default();
    for _ in 0..rounds(1000) {
        let (pass, salt) = (random.up_to(40), random.up_to(40));
        let p = Argon2IdParameters {
            memcost_bytes: 1024 * (1 + random.below(200) as u64),
            iterations: 1 + random.below(3) as u32,
            lanes: 1 + random.below(5) as u32,
        };
        let size = 1 + random.below(100);
        let l = library::kdf_argon2id_derive(&pass, &salt, &p, size);
        count.same(
            &l,
            &rust::kdf_argon2id_derive(&pass, &salt, &p, size),
            (pass, salt, p, size),
        );
    }
    count.print("Argon2id");

    let p = crate::crypto_util::ARGON2ID_PARAMETERS_DEFAULT;
    let time = |f: &dyn Fn()| {
        let start = std::time::Instant::now();
        f();
        start.elapsed()
    };
    let l =
        time(&|| drop(library::kdf_argon2id_derive(b"password", b"some salt", &p, 64).unwrap()));
    let r = time(&|| drop(rust::kdf_argon2id_derive(b"password", b"some salt", &p, 64).unwrap()));
    println!("with the parameters of cryptenroll: library {l:?}, rust {r:?}");
}
