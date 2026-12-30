use super::*;

/// Size of the key, of a block, where the key is, where the vector is, and how much more belongs to the key for dm-crypt
type Row = (usize, usize, usize, usize, usize);

/// `tcrypt_cipher` in tcrypt.c: only for old volumes, names, mode, size of all keys, ciphers
#[rustfmt::skip]
const TABLE: [(bool, &str, &str, usize, &[Row]); 36] = [
    (false, "aes", "xts-plain64", 64, &[(64, 16, 0, 32, 0)]),
    (false, "serpent", "xts-plain64", 64, &[(64, 16, 0, 32, 0)]),
    (false, "twofish", "xts-plain64", 64, &[(64, 16, 0, 32, 0)]),
    (false, "twofish-aes", "xts-plain64", 128, &[(64, 16, 0, 64, 0), (64, 16, 32, 96, 0)]),
    (false, "serpent-twofish-aes", "xts-plain64", 192, &[(64, 16, 0, 96, 0), (64, 16, 32, 128, 0), (64, 16, 64, 160, 0)]),
    (false, "aes-serpent", "xts-plain64", 128, &[(64, 16, 0, 64, 0), (64, 16, 32, 96, 0)]),
    (false, "aes-twofish-serpent", "xts-plain64", 192, &[(64, 16, 0, 96, 0), (64, 16, 32, 128, 0), (64, 16, 64, 160, 0)]),
    (false, "serpent-twofish", "xts-plain64", 128, &[(64, 16, 0, 64, 0), (64, 16, 32, 96, 0)]),
    (false, "camellia", "xts-plain64", 64, &[(64, 16, 0, 32, 0)]),
    (false, "kuznyechik", "xts-plain64", 64, &[(64, 16, 0, 32, 0)]),
    (false, "kuznyechik-camellia", "xts-plain64", 128, &[(64, 16, 0, 64, 0), (64, 16, 32, 96, 0)]),
    (false, "twofish-kuznyechik", "xts-plain64", 128, &[(64, 16, 0, 64, 0), (64, 16, 32, 96, 0)]),
    (false, "serpent-camellia", "xts-plain64", 128, &[(64, 16, 0, 64, 0), (64, 16, 32, 96, 0)]),
    (false, "aes-kuznyechik", "xts-plain64", 128, &[(64, 16, 0, 64, 0), (64, 16, 32, 96, 0)]),
    (false, "camellia-serpent-kuznyechik", "xts-plain64", 192, &[(64, 16, 0, 96, 0), (64, 16, 32, 128, 0), (64, 16, 64, 160, 0)]),
    (false, "aes", "lrw-benbi", 48, &[(48, 16, 32, 0, 0)]),
    (false, "serpent", "lrw-benbi", 48, &[(48, 16, 32, 0, 0)]),
    (false, "twofish", "lrw-benbi", 48, &[(48, 16, 32, 0, 0)]),
    (false, "twofish-aes", "lrw-benbi", 96, &[(48, 16, 32, 0, 0), (48, 16, 64, 0, 0)]),
    (false, "serpent-twofish-aes", "lrw-benbi", 144, &[(48, 16, 32, 0, 0), (48, 16, 64, 0, 0), (48, 16, 96, 0, 0)]),
    (false, "aes-serpent", "lrw-benbi", 96, &[(48, 16, 32, 0, 0), (48, 16, 64, 0, 0)]),
    (false, "aes-twofish-serpent", "lrw-benbi", 144, &[(48, 16, 32, 0, 0), (48, 16, 64, 0, 0), (48, 16, 96, 0, 0)]),
    (false, "serpent-twofish", "lrw-benbi", 96, &[(48, 16, 32, 0, 0), (48, 16, 64, 0, 0)]),
    (true, "aes", "cbc-tcw", 64, &[(32, 16, 32, 0, 32)]),
    (true, "serpent", "cbc-tcw", 64, &[(32, 16, 32, 0, 32)]),
    (true, "twofish", "cbc-tcw", 64, &[(32, 16, 32, 0, 32)]),
    (true, "twofish-aes", "cbci-tcrypt", 96, &[(32, 16, 32, 0, 0), (32, 16, 64, 0, 32)]),
    (true, "serpent-twofish-aes", "cbci-tcrypt", 128, &[(32, 16, 32, 0, 0), (32, 16, 64, 0, 0), (32, 16, 96, 0, 32)]),
    (true, "aes-serpent", "cbci-tcrypt", 96, &[(32, 16, 32, 0, 0), (32, 16, 64, 0, 32)]),
    (true, "aes-twofish-serpent", "cbci-tcrypt", 128, &[(32, 16, 32, 0, 0), (32, 16, 64, 0, 0), (32, 16, 96, 0, 32)]),
    (true, "serpent-twofish", "cbci-tcrypt", 96, &[(32, 16, 32, 0, 0), (32, 16, 64, 0, 32)]),
    (true, "cast5", "cbc-tcw", 40, &[(16, 8, 32, 0, 24)]),
    (true, "des3_ede", "cbc-tcw", 48, &[(24, 8, 32, 0, 24)]),
    (true, "blowfish_le", "cbc-tcrypt", 80, &[(56, 8, 32, 0, 24)]),
    (true, "blowfish_le-aes", "cbc-tcrypt", 120, &[(56, 8, 32, 0, 0), (32, 16, 88, 0, 32)]),
    (true, "serpent-blowfish_le-aes", "cbc-tcrypt", 152, &[(32, 16, 32, 0, 0), (56, 8, 64, 0, 0), (32, 16, 120, 0, 32)]),
];

#[test]
fn chains_are_those_of_the_table() {
    let ours = chains();
    assert_eq!(ours.len(), TABLE.len());
    for ((legacy, chain), row) in ours.iter().zip(TABLE) {
        let links: Vec<Row> = chain
            .links
            .iter()
            .map(|l| (l.key, l.block, l.key_at, l.iv_at, l.extra))
            .collect();
        let all = (
            *legacy,
            &chain.name()[..],
            chain.mode(),
            chain.key_size,
            &links[..],
        );
        assert_eq!(all, row);
    }
}

/// A volume that needs only what the kernel has for everybody. `flags` as in [`TcryptParams`].
fn header(p: &TcryptParams<'_>, veracrypt: bool, iterations: u32) -> [u8; 512] {
    let mut plain = [0u8; ENCRYPTED];
    plain[..4].copy_from_slice(if veracrypt { b"VERA" } else { b"TRUE" });
    plain[4..6].copy_from_slice(&5u16.to_be_bytes());
    plain[28..36].copy_from_slice(&(4u64 << 20).to_be_bytes());
    plain[36..44].copy_from_slice(&(8u64 << 20).to_be_bytes());
    plain[44..52].copy_from_slice(&131_072u64.to_be_bytes());
    plain[64..68].copy_from_slice(&512u32.to_be_bytes());
    for (i, b) in plain[KEYS..].iter_mut().enumerate() {
        *b = i as u8;
    }
    let keys = crc32::crc32(&plain[KEYS..]);
    plain[8..12].copy_from_slice(&keys.to_be_bytes());
    let all = crc32::crc32(&plain[..188]);
    plain[188..192].copy_from_slice(&all.to_be_bytes());

    let salt = [3; SALT];
    let password = password(p).unwrap();
    let key = Hash::Sha512
        .pbkdf2(&password, &salt, iterations, HEADER_KEY)
        .unwrap();
    let mut out = [3; 512];
    let cipher = KernelCipher::new("xts(aes)", &key[..64]).unwrap();
    let input = plain.to_vec();
    cipher
        .crypt(Direction::Encrypt, &[0; 16], &input, &mut plain)
        .unwrap();
    out[SALT..].copy_from_slice(&plain);
    out
}

fn params<'a>(passphrase: &'a [u8], keyfiles: &'a [String], flags: u32) -> TcryptParams<'a> {
    TcryptParams {
        passphrase,
        keyfiles,
        flags,
        veracrypt_pim: 0,
    }
}

fn file(name: &str, content: &[u8]) -> String {
    let path = std::env::temp_dir().join(format!("test-tcrypt-{name}-{}", std::process::id()));
    std::fs::write(&path, content).unwrap();
    path.to_str().unwrap().to_owned()
}

/// Whether the kernel lets us have AES, which it need not.
fn no_kernel() -> bool {
    let none = KernelCipher::new("xts(aes)", &(0..64).collect::<Vec<u8>>()).is_err();
    if none {
        println!("the kernel does not let us have xts(aes), nothing tested");
    }
    none
}

#[test]
fn headers() {
    if no_kernel() {
        return;
    }
    let p = params(b"secret", &[], 0);
    let good = header(&p, false, 1000);
    let mut disk = vec![0; 1 << 20];
    disk[..512].copy_from_slice(&good);
    let path = file("header", &disk);
    let device = Device::new(&path).unwrap();
    let v = Tcrypt::load(&device, &p).unwrap();
    assert_eq!(
        (&v.chain.name()[..], v.chain.mode(), v.data_offset()),
        ("aes", "xts-plain64", 256)
    );
    let key: Vec<u8> = (0..64).collect();
    assert_eq!(v.volume_key().unwrap()[..], key[..]);
    let s = v.setup(&device).unwrap();
    assert_eq!(
        (s.size, s.offset, s.iv_offset, s.shared),
        (Some(16384), 256, 256, false)
    );
    assert_eq!(
        (s.ciphers.len(), &s.ciphers[0].0[..], &s.ciphers[0].1[..]),
        (1, "aes-xts-plain64", &key[..])
    );

    assert_eq!(
        Tcrypt::load(&device, &params(b"wrong", &[], 0)).err(),
        Some(Errno::EPERM)
    );
    let hidden = params(b"secret", &[], CRYPT_TCRYPT_HIDDEN_HEADER);
    assert_eq!(Tcrypt::load(&device, &hidden).err(), Some(Errno::EPERM));

    // Any other bit of the ciphertext damages 16 bytes of the header, which one of the checksums is for, or the signature.
    for at in (SALT..512).step_by(5) {
        disk[at] ^= 1;
        std::fs::write(&path, &disk).unwrap();
        let r = Tcrypt::load(&device, &p).err();
        assert!(
            matches!(r, Some(Errno::EPERM | Errno::EINVAL)),
            "{at} {r:?}"
        );
        disk[at] ^= 1;
    }

    // The two places for the header of a hidden volume
    for at in [65536, (1 << 20) - 1536] {
        let mut disk = vec![0; 1 << 20];
        disk[at..at + 512].copy_from_slice(&good);
        std::fs::write(&path, &disk).unwrap();
        let v = Tcrypt::load(&device, &hidden).unwrap();
        assert_eq!(v.setup(&device).unwrap().size, Some(8192));
    }
    std::fs::write(&path, [0; 100]).unwrap();
    assert_eq!(Tcrypt::load(&device, &p).err(), Some(Errno::EIO));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn veracrypt_volumes_are_only_opened_on_request() {
    if no_kernel() {
        return;
    }
    let mut p = params(b"secret", &[], CRYPT_TCRYPT_VERA_MODES);
    p.veracrypt_pim = 1;
    let path = file("veracrypt", &header(&p, true, 16000));
    let device = Device::new(&path).unwrap();
    assert!(Tcrypt::load(&device, &p).is_ok());
    p.veracrypt_pim = u32::MAX;
    assert_eq!(Tcrypt::load(&device, &p).err(), Some(Errno::EINVAL));
    assert_eq!(
        Tcrypt::load(&device, &params(b"secret", &[], 0)).err(),
        Some(Errno::EPERM)
    );
    std::fs::remove_file(path).unwrap();
}

#[test]
fn passwords() {
    let empty: [String; 0] = [];
    let of = |p: &[u8], k: &[String], flags| password(&params(p, k, flags)).map(|p| p.to_vec());
    assert_eq!(of(b"abc", &empty, 0).unwrap(), b"abc");
    assert_eq!(of(&[b'a'; 65], &empty, 0), Err(Errno::EPERM));
    assert_eq!(
        of(&[b'a'; 65], &empty, CRYPT_TCRYPT_VERA_MODES)
            .unwrap()
            .len(),
        65
    );
    assert_eq!(
        of(&[b'a'; 129], &empty, CRYPT_TCRYPT_VERA_MODES),
        Err(Errno::EPERM)
    );

    let one = [file("one", b"a")];
    // The register of CRC-32 after "a", without the complement at the end
    let state = (!crc32::crc32(b"a")).to_be_bytes();
    let pool = of(b"\x01", &one, 0).unwrap();
    assert_eq!(
        (pool.len(), pool[0], pool[1], pool[4]),
        (64, state[0].wrapping_add(1), state[1], 0)
    );
    let long = [file("long", &[7; 1000])];
    assert_eq!(
        of(&[1; 65], &long, CRYPT_TCRYPT_VERA_MODES).unwrap().len(),
        128
    );
    assert_eq!(
        of(b"", &["/nonexistent/key".to_owned()], 0),
        Err(Errno::EIO)
    );
    for f in one.iter().chain(&long) {
        std::fs::remove_file(f).unwrap();
    }
}

#[test]
fn sizes() {
    assert_eq!((sectors(0), sectors(1024)), (None, Some(2)));
}

#[test]
fn an_active_volume() {
    let path = file("active", b"");
    let device = Device::new(&path).unwrap();
    let active = |c: &[&str], mode, size| Tcrypt::active(c, mode, size, 256, Some(&device));
    let v = active(&["serpent", "twofish", "aes"], "xts-plain64", 192).unwrap();
    assert_eq!(
        (v.chain.name().as_str(), v.data_offset()),
        ("serpent-twofish-aes", 256)
    );
    assert_eq!(v.volume_key().err(), Some(Errno::ENOTSUP));
    assert_eq!(v.setup(&device).err(), Some(Errno::ENOTSUP));
    assert!(active(&["aes", "twofish"], "xts-plain64", 128).is_none());
    assert!(active(&["aes"], "xts-plain64", 32).is_none());
    std::fs::remove_file(path).unwrap();
}
