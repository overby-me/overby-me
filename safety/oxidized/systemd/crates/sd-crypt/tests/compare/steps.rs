// Included twice by ../compare.rs, once with the binding to libcryptsetup in scope and once with the crate: what a step of a comparison
// does, and what it prints.

/// Bytes: `hex:00ff`, `@FILE`, or as they are. `-` is nothing.
fn bytes(s: &str) -> Vec<u8> {
    if s == "-" {
        Vec::new()
    } else if let Some(h) = s.strip_prefix("hex:") {
        sd_basic::hexdecoct::unhexmem(h).unwrap()
    } else if let Some(path) = s.strip_prefix('@') {
        std::fs::read(path).unwrap()
    } else {
        s.as_bytes().to_vec()
    }
}

fn some(s: &str) -> Option<&str> {
    (s != "-").then_some(s)
}

fn number(s: &str) -> u64 {
    if let Some(n) = s.strip_prefix('-') {
        return n.parse::<u64>().unwrap().wrapping_neg();
    }
    s.strip_prefix("0x").map_or_else(
        || s.parse().unwrap(),
        |h| u64::from_str_radix(h, 16).unwrap(),
    )
}

fn show(r: Result<impl std::fmt::Debug, sd_basic::Errno>) {
    match r {
        Ok(v) => println!("ok {v:?}"),
        Err(e) => println!("{e:?}"),
    }
}

fn step(cd: &mut Option<CryptDevice>, f: &[&str]) {
    let int = |i: usize| number(f[i]) as i64 as i32;
    let n32 = |i: usize| number(f[i]) as u32;
    let new = match f[0] {
        "init" => Some(CryptDevice::init(f[1])),
        "init_data" => Some(CryptDevice::init_data_device(f[1], f[2])),
        "init_by_name" => Some(CryptDevice::init_by_name(f[1])),
        _ => None,
    };
    if let Some(new) = new {
        show(new.as_ref().map(drop).map_err(|e| *e));
        *cd = new.ok();
        return;
    }
    match f[0] {
        "deactivate_by_name" => return show(crypt_deactivate_by_name(f[1], n32(2))),
        "drop" => return *cd = None,
        _ => {}
    }
    let Some(cd) = cd else {
        return println!("no context");
    };
    match f[0] {
        "set_data" => show(cd.set_data_device(f[1])),
        "load" => show(cd.load(some(f[1]).map(|t| match t {
            "LUKS1" => CRYPT_LUKS1,
            "LUKS2" => CRYPT_LUKS2,
            "BITLK" => CRYPT_BITLK,
            "VERITY" => CRYPT_VERITY,
            "INTEGRITY" => CRYPT_INTEGRITY,
            "TCRYPT" => CRYPT_TCRYPT,
            other => panic!("{other}"),
        }))),
        // passphrase, key files, flags, PIM
        "load_tcrypt" => {
            let keyfiles: Vec<String> = some(f[2])
                .map(|k| k.split(',').map(str::to_owned).collect())
                .unwrap_or_default();
            show(cd.load_tcrypt(&TcryptParams {
                passphrase: &bytes(f[1]),
                keyfiles: &keyfiles,
                flags: n32(3),
                veracrypt_pim: n32(4),
            }));
        }
        "load_verity" => show(cd.load_verity(
            &VerityParams {
                fec_device: some(f[2]),
                hash_area_offset: number(f[1]),
                fec_area_offset: number(f[3]),
                fec_roots: n32(4),
            },
            None,
        )),
        // offset, hash, data, salt, type, sizes of blocks, number of blocks, UUID
        "verity_without_header" => show(cd.load_verity(
            &VerityParams {
                fec_device: None,
                hash_area_offset: number(f[1]),
                fec_area_offset: 0,
                fec_roots: 0,
            },
            Some(&VerityWithoutHeader {
                hash_name: some(f[2]),
                data_device: f[3],
                salt: Some(&bytes(f[4])),
                salt_size: 0,
                hash_type: n32(5),
                data_block_size: n32(6),
                hash_block_size: n32(7),
                data_size: number(f[8]),
                uuid: some(f[9]),
            }),
        )),
        "format_verity" => show(cd.format_verity(f[1], f[2], n32(3), n32(4), &bytes(f[5]))),
        "has_signature" => show(cd.verity_has_signature()),
        "load_integrity" => show(cd.load_integrity(n32(1), n32(2), f[3])),
        "activate_key" => show(cd.activate_by_volume_key(some(f[1]), &bytes(f[2]), n32(3))),
        "activate_signed" => {
            show(cd.activate_by_signed_key(f[1], &bytes(f[2]), &bytes(f[3]), n32(4)));
        }
        "key" => show(
            cd.volume_key_get(int(1), &bytes(f[2]))
                .map(|(slot, key)| (slot, sd_basic::hexdecoct::hexmem(&key))),
        ),
        "deactivate" => show(cd.deactivate_by_name(f[1], n32(2))),
        "active" => println!("{}", cd.is_active(f[1])),
        "info" => println!(
            "type {:?} uuid {:?} device {:?} key size {:?} cipher {:?} {:?} offset {}",
            cd.header_type(),
            cd.uuid(),
            cd.device_name(),
            cd.volume_key_size(),
            cd.cipher(),
            cd.cipher_mode(),
            cd.data_offset(),
        ),
        "keyring" => show(cd.volume_key_keyring(f[1] == "1")),
        "activate_pass" => {
            show(cd.activate_by_passphrase(some(f[1]), int(2), &bytes(f[3]), n32(4)))
        }
        "resize" => show(cd.resize(f[1], number(f[2]))),
        "wipe" => show(cd.wipe_zero(f[1], number(f[2]) as usize)),
        other => assert!(more_steps(cd, f), "{other}"),
    }
}

/// Runs the steps, each of which is a line. Its result follows it.
pub fn run(steps: &str) {
    let mut cd = None;
    for line in steps.lines().map(str::trim).filter(|l| !l.is_empty()) {
        println!("> {line}");
        let f: Vec<&str> = line.split_ascii_whitespace().collect();
        if f[0] == "sh" {
            super::shell(line.strip_prefix("sh ").unwrap());
        } else {
            step(&mut cd, &f);
        }
    }
}
