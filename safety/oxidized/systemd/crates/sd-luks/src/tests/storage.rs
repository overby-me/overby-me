use super::*;

/// As root in a virtual machine this also tests the other way, for ciphers that sockets do not have.
#[test]
fn there_and_back() {
    let path = std::env::temp_dir().join(format!("test-storage-{}", std::process::id()));
    std::fs::File::create(&path)
        .unwrap()
        .set_len(1 << 20)
        .unwrap();
    let path = path.into_os_string().into_string().unwrap();
    let device = Device::new(&path).unwrap();
    let vm = std::env::var("SYSTEMD_CRYPTSETUP_TEST_VM").is_ok();
    for (spec, size) in [
        ("aes-xts-plain64", 64),
        ("cipher_null-ecb", 0),
        ("serpent-xts-plain64", 64),
        ("twofish-cbc-essiv:sha256", 32),
        ("aes-cbc-plain", 16),
        ("camellia-xts-plain64", 32),
    ] {
        let cipher = CipherSpec::parse(spec).unwrap();
        let encryption = Encryption {
            cipher: &cipher,
            key: &(0..size as u8).collect::<Vec<u8>>(),
            sector_size: 512,
        };
        let s = match Storage::open(&device, 4096, 8192, encryption) {
            Ok(s) => s,
            Err(Errno::ENOTSUP) if !vm => {
                println!("{spec} not tested");
                continue;
            }
            Err(e) => panic!("{spec}: {e}"),
        };
        let plain: Vec<u8> = (0..8192u32).map(|i| (i / 7) as u8).collect();
        s.write(&mut plain.clone(), 0).unwrap();
        s.write(&mut plain[..512].to_vec(), 1024).unwrap();
        let mut back = vec![0; 1536];
        s.read(&mut back, 0).unwrap();
        assert_eq!(back[..1024], plain[..1024], "{spec}");
        assert_eq!(back[1024..], plain[..512], "{spec}");
        assert_eq!(s.read(&mut [0; 512], 8192), Err(Errno::EINVAL));
        assert_eq!(s.write(&mut [0; 512], u64::MAX - 100), Err(Errno::EINVAL));
        drop(s);
        // Nothing around it was touched, and it is not the plain text.
        let mut raw = vec![0; 16384];
        device.read_at(&mut raw, 0).unwrap();
        assert!(
            raw[..4096]
                .iter()
                .chain(&raw[4096 + 8192..])
                .all(|b| *b == 0)
        );
        assert_eq!(raw[4096..4608] == plain[..512], cipher.is_null());
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn odd_sizes() {
    let path = std::env::temp_dir().join(format!("test-storage-odd-{}", std::process::id()));
    std::fs::write(&path, [0; 4096]).unwrap();
    let device = Device::new(path.to_str().unwrap()).unwrap();
    let cipher = CipherSpec::parse("aes-xts-plain64").unwrap();
    let encryption = Encryption {
        cipher: &cipher,
        key: &(0..32).collect::<Vec<u8>>(),
        sector_size: 512,
    };
    for (offset, size) in [(0, 0), (0, 100), (100, 512)] {
        let r = Storage::open(&device, offset, size, encryption);
        assert_eq!(r.map(drop), Err(Errno::EINVAL));
    }
    std::fs::remove_file(path).unwrap();
}
