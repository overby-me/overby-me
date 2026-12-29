use super::*;

const ALGORITHMS: [&str; 3] = ["aes", "aria", "camellia"];
const MODES: [&str; 3] = ["cbc", "cfb", "ctr"];

/// All names of ciphers that there are in Rust.
fn names() -> Vec<String> {
    let mut names = vec!["aes-128-xts".to_owned(), "aes-256-xts".to_owned()];
    for algorithm in ALGORITHMS {
        for bits in [128, 192, 256] {
            names.extend(MODES.map(|mode| format!("{algorithm}-{bits}-{mode}")));
        }
    }
    names
}

/// What one of them encrypts the other has to decrypt, and what is damaged has to come to the same.
#[test]
#[ignore = "needs libcrypto"]
fn ciphers() {
    need_library();
    let mut random = Random::new();
    let (mut encrypted, mut decrypted) = (Count::default(), Count::default());
    for name in names() {
        let (key_length, iv_length) = library::openssl_cipher_lengths(&name).unwrap();
        for n in [name.clone(), name.to_uppercase()] {
            assert_eq!(
                rust::openssl_cipher_lengths(&n),
                Ok((key_length, iv_length)),
                "{n}"
            );
        }
        for i in 0..rounds(500) {
            let key = random.any_of(&[0, 0, 0, 1, 9].map(|n| key_length + n));
            let iv = random.bytes(iv_length);
            let data = if i < 100 {
                random.bytes(i)
            } else {
                random.up_to(5000)
            };
            let l = library::openssl_encrypt(&name, &key, &iv, &data);
            let r = rust::openssl_encrypt(&name, &key, &iv, &data);
            encrypted.same(&l, &r, (&name, data.len()));
            let Ok(ciphertext) = l else { continue };
            for c in [ciphertext.clone(), random.damage(&ciphertext)] {
                let l = library::openssl_decrypt(&name, &key, &iv, &c);
                let r = rust::openssl_decrypt(&name, &key, &iv, &c);
                if c == ciphertext {
                    assert_eq!(r.as_deref(), Ok(&data[..]), "{name}");
                }
                decrypted.same(&l, &r, (&name, c.len()));
            }
        }
        // Lengths that are wrong
        for (key, iv) in [
            (key_length - 1, iv_length),
            (key_length, iv_length - 1),
            (key_length, iv_length + 1),
            (0, 0),
        ] {
            let (key, iv) = (vec![1; key], vec![2; iv]);
            let l = library::openssl_encrypt(&name, &key, &iv, b"some more than sixteen bytes");
            let r = rust::openssl_encrypt(&name, &key, &iv, b"some more than sixteen bytes");
            assert!(l.is_err() && l == r, "{name}: {l:?} {r:?}");
        }
    }
    encrypted.print("encryption");
    decrypted.print("decryption");

    // XTS with twice the same key
    let l = library::openssl_encrypt("aes-256-xts", &[7; 64], &[0; 16], &[0; 32]);
    let r = rust::openssl_encrypt("aes-256-xts", &[7; 64], &[0; 16], &[0; 32]);
    assert!(l.is_err() && l == r, "{l:?} {r:?}");
}

/// As the sealing of secrets with a TPM uses them.
#[test]
#[ignore = "needs libcrypto"]
fn in_pieces() {
    need_library();
    let mut random = Random::new();
    let mut count = Count::default();
    for _ in 0..rounds(5000) {
        let (algorithm, bits, mode) = (
            random.pick(&ALGORITHMS),
            random.pick(&[128, 192, 256]),
            random.pick(&MODES),
        );
        let (key, iv) = (
            random.any_of(&[16, 24, 32]),
            random.any_of(&[0, 15, 16, 16, 17]),
        );
        let data: Vec<_> = (0..random.below(6)).map(|_| random.up_to(100)).collect();
        let data: Vec<_> = data.iter().map(|d| &d[..]).collect();
        let l = library::openssl_cipher_many(algorithm, bits, mode, &key, &iv, &data);
        let r = rust::openssl_cipher_many(algorithm, bits, mode, &key, &iv, &data);
        count.same(&l, &r, (algorithm, bits, mode, key.len(), iv.len()));
    }
    count.print("encryption in pieces");
}

#[test]
#[ignore = "needs libcrypto"]
fn gcm() {
    need_library();
    let mut random = Random::new();
    let mut opened = Count::default();
    for i in 0..rounds(3000) {
        let bits = random.pick(&[128, 192, 256]);
        let name = format!("aes-{bits}-gcm");
        assert_eq!(
            rust::openssl_cipher_lengths(&name),
            library::openssl_cipher_lengths(&name)
        );
        let (key, iv) = (random.bytes(bits / 8), random.bytes(12));
        let data = if i < 100 {
            random.bytes(i)
        } else {
            random.up_to(3000)
        };
        let (mut tag_l, mut tag_r) = ([0; 16], [0; 16]);
        let l = library::openssl_aead_encrypt(&name, &key, &iv, &data, &mut tag_l).unwrap();
        let r = rust::openssl_aead_encrypt(&name, &key, &iv, &data, &mut tag_r).unwrap();
        assert_eq!((&l, tag_l), (&r, tag_r), "{name}");

        let mut wrong_tag = tag_l;
        wrong_tag[random.below(16)] ^= 1 << random.below(8);
        for (c, t) in [
            (l.clone(), tag_l),
            (random.damage(&l), tag_l),
            (l, wrong_tag),
        ] {
            let open = |r: Result<Option<_>>| {
                r.map(|o: Option<sd_basic::memory_util::Erased>| o.map(|o| o.to_vec()))
            };
            let l = open(library::openssl_aead_decrypt(&name, &key, &iv, &c, &t));
            let r = open(rust::openssl_aead_decrypt(&name, &key, &iv, &c, &t));
            opened.same(&l, &r, (&name, c.len()));
        }
    }
    opened.print("GCM");
}
