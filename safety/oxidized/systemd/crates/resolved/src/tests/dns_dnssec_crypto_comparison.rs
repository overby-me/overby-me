//! Both ways with the same keys and signatures, and with damaged ones: docs/TESTING.md, "With other things".

use sd_basic::Result;
use sd_basic::hexdecoct::hexmem;
use sd_shared::crypto_util::{
    NID_SECP384R1, NID_X9_62_PRIME256V1, Pkey, digest_and_sign, ecc_pkey_new,
    ecc_pkey_to_curve_x_y, openssl_pubkey_from_pem, rsa_pkey_to_n_e,
};

use super::{Digest, library, rust};

struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 8) as usize % n
    }

    fn damage(&mut self, data: &[u8]) -> Vec<u8> {
        let mut data = data.to_vec();
        let i = self.below(data.len());
        match self.below(8) {
            0 => drop(data.remove(i)),
            1 => data.insert(0, 0),
            2 => data.fill(0),
            3 => data.fill(0xff),
            _ => data[i] ^= 1 << self.below(8),
        }
        data
    }
}

/// Counts, and returns whether one of them found it valid.
fn same(l: Result<bool>, r: Result<bool>, n: &mut [usize; 3], what: &[&[u8]]) {
    n[0] += 1;
    n[1] += usize::from(l == Ok(true));
    // An error and a signature that is wrong both make an answer bogus, except for EOPNOTSUPP.
    assert_eq!(
        l == Ok(true),
        r == Ok(true),
        "{l:?} {r:?} {:?}",
        what.iter().map(hexmem).collect::<Vec<_>>()
    );
    assert!(r != Err(sd_basic::Errno::EOPNOTSUPP));
    n[2] += usize::from(l != r);
}

fn rounds() -> usize {
    std::env::var("N").map_or(3000, |n| n.parse().unwrap())
}

#[test]
#[ignore = "needs libcrypto and openssl"]
fn comparison_of_dnssec() {
    library::dlopen_libcrypto().expect("libcrypto.so.4 or .3 has to be in $LD_LIBRARY_PATH");
    let mut random =
        Random(std::env::var("SEED").map_or(1, |s| s.parse().unwrap()) ^ 0x9e37_79b9_7f4a_7c15);
    let openssl = |args: &[&str]| {
        let out = std::process::Command::new("openssl")
            .args(args)
            .output()
            .expect("openssl has to be in $PATH");
        assert!(out.status.success());
        out.stdout
    };

    let mut n = [0; 3];
    let keys: Vec<_> = [1024, 2048, 4096]
        .iter()
        .map(|bits| {
            Pkey::from_pem(&openssl(&["genrsa", &bits.to_string()]))
                .unwrap()
                .unwrap()
        })
        .collect();
    for i in 0..rounds() {
        let key = &keys[i % keys.len()];
        let (modulus, exponent) = rsa_pkey_to_n_e(key).unwrap();
        let (d, name) = [
            (Digest::Sha1, "SHA1"),
            (Digest::Sha256, "SHA256"),
            (Digest::Sha512, "SHA512"),
        ][i % 9 / 3];
        let data = [i as u8; 20];
        let hash = library::digest(d, &[&data]).unwrap();
        assert_eq!(rust::digest(d, &[&data[..7], &data[7..]]).unwrap(), hash);
        let mut a = [
            digest_and_sign(Some(name), key, &data).unwrap(),
            hash,
            exponent,
            modulus,
        ];
        if i % 4 != 0 {
            let which = random.below(4);
            a[which] = random.damage(&a[which]);
        }
        let l = library::dnssec_rsa_verify_raw(d, &a[0], &a[1], &a[2], &a[3]);
        same(
            l,
            rust::dnssec_rsa_verify_raw(d, &a[0], &a[1], &a[2], &a[3]),
            &mut n,
            &[&a[0], &a[1], &a[2], &a[3]],
        );
    }
    println!(
        "RSA: {} cases, {} valid, {} with another error",
        n[0], n[1], n[2]
    );

    let mut n = [0; 3];
    for i in 0..rounds() {
        let (nid, curve, d, name, size) = [
            (
                NID_X9_62_PRIME256V1,
                c"prime256v1",
                Digest::Sha256,
                "SHA256",
                32,
            ),
            (NID_SECP384R1, c"secp384r1", Digest::Sha384, "SHA384", 48),
        ][i % 2];
        let key = ecc_pkey_new(nid).unwrap();
        let (_, x, y) = ecc_pkey_to_curve_x_y(&key).unwrap();
        let data = [i as u8; 20];
        let der = digest_and_sign(Some(name), &key, &data).unwrap();
        let [r, s] = library::tests::numbers(&der).map(|n| library::tests::pad(n, size));
        let mut a = [
            r,
            s,
            library::digest(d, &[&data]).unwrap(),
            [&[4][..], &x, &y].concat(),
        ];
        if i % 4 != 0 {
            let which = random.below(4);
            a[which] = random.damage(&a[which]);
        }
        // dnssec_ecdsa_verify() writes this byte. With 6 or 7 it would be another form of the same point, which only OpenSSL knows.
        a[3][0] = 4;
        let l = library::dnssec_ecdsa_verify_raw(d, curve, &a[0], &a[1], &a[2], &a[3]);
        same(
            l,
            rust::dnssec_ecdsa_verify_raw(d, curve, &a[0], &a[1], &a[2], &a[3]),
            &mut n,
            &[&a[0], &a[1], &a[2], &a[3]],
        );
    }
    println!(
        "ECDSA: {} cases, {} valid, {} with another error",
        n[0], n[1], n[2]
    );

    let mut n = [0; 3];
    for i in 0..rounds() {
        let key = Pkey::generate_ed25519().unwrap();
        let pem = sd_shared::crypto_util::openssl_pubkey_to_pem(&key).unwrap();
        assert!(openssl_pubkey_from_pem(pem.as_bytes()).is_ok());
        let text: String = pem.lines().filter(|l| !l.starts_with('-')).collect();
        let public = sd_basic::hexdecoct::unbase64mem(&text).unwrap()[12..].to_vec();
        let data = vec![i as u8; 20];
        let mut a = [digest_and_sign(None, &key, &data).unwrap(), data, public];
        if i % 4 != 0 {
            let which = random.below(3);
            a[which] = random.damage(&a[which]);
        }
        let l = library::dnssec_eddsa_verify_raw(&a[0], &a[1], &a[2]);
        same(
            l,
            rust::dnssec_eddsa_verify_raw(&a[0], &a[1], &a[2]),
            &mut n,
            &[&a[0], &a[1], &a[2]],
        );
    }
    println!(
        "Ed25519: {} cases, {} valid, {} with another error",
        n[0], n[1], n[2]
    );
}
