// Included after the steps of `sd-crypt`, the same way: those that are only for LUKS. `false` for one that is not known.

fn more_steps(cd: &CryptDevice, f: &[&str]) -> bool {
    let int = |i: usize| number(f[i]) as i64 as i32;
    let n32 = |i: usize| number(f[i]) as u32;
    match f[0] {
        // cipher, mode, UUID, key, size of sectors, label, subsystem
        "format" => show(cd.format_luks2(&Luks2Format {
            cipher: f[1],
            cipher_mode: f[2],
            uuid: some(f[3]),
            volume_key: &bytes(f[4]),
            pbkdf: None,
            sector_size: n32(5),
            label: some(f[6]),
            subsystem: some(f[7]),
        })),
        // UUID, size of the key, of sectors, label, device for the data, integrity
        "format_new" => show(cd.format_luks2_new_key(&Luks2NewKey {
            uuid: f[1],
            volume_key_size: number(f[2]) as usize,
            sector_size: n32(3),
            label: some(f[4]).unwrap_or_default(),
            data_device: some(f[5]),
            integrity: some(f[6]),
        })),
        // kind, hash, milliseconds, iterations, memory, threads, flags
        "pbkdf" => show(cd.set_pbkdf_type(&PbkdfType {
            kind: std::ffi::CString::new(f[1]).unwrap(),
            hash: std::ffi::CString::new(f[2]).unwrap(),
            time_ms: n32(3),
            iterations: n32(4),
            max_memory_kb: n32(5),
            parallel_threads: n32(6),
            flags: n32(7),
        })),
        "minimal_pbkdf" => show(cd.set_minimal_pbkdf()),
        "default_pbkdf" => show(cd.set_default_pbkdf_type(&std::ffi::CString::new(f[1]).unwrap())),
        "metadata_size" => show(cd.set_metadata_size(number(f[1]), number(f[2]))),
        "data_offset" => show(cd.set_data_offset(number(f[1]))),
        "locking" => show(cd.metadata_locking(f[1] == "1")),
        "add" => show(cd.keyslot_add_by_volume_key(int(1), &bytes(f[2]), &bytes(f[3]))),
        "add_own" => show(cd.keyslot_add_by_own_volume_key(number(f[1]) as usize, &bytes(f[2]))),
        "destroy" => show(cd.keyslot_destroy(int(1))),
        "slots" => {
            let all: Vec<String> = (-2..34)
                .map(|i| (i, cd.keyslot_status(i), cd.keyslot_is_active(i)))
                .filter(|s| s.1 != CRYPT_SLOT_INACTIVE)
                .map(|(i, s, a)| format!("{i}:{s}{}", if a { "a" } else { "" }))
                .collect();
            println!(
                "slots {} of {} {}, {} tokens",
                all.join(" "),
                cd.keyslot_max(CRYPT_LUKS2),
                cd.keyslot_max(CRYPT_LUKS1),
                cd.token_max(CRYPT_LUKS2)
            );
        }
        "token" => show(cd.token_json_get(int(1)).map(|t| t.replace("\\/", "/"))),
        "set_token" => {
            let json = f[2..].join(" ");
            show(cd.token_json_set(int(1), some(&json)));
        }
        "activate_own" => show(cd.activate_by_own_volume_key(f[1], number(f[2]) as usize, n32(3))),
        "token_status" => {
            let all: Vec<String> = (-1..33)
                .map(|i| (i, cd.token_status(i)))
                .filter(|(_, s)| s.0 != CRYPT_TOKEN_INACTIVE)
                .map(|(i, s)| format!("{i}:{}:{}", s.0, s.1.unwrap_or_default()))
                .collect();
            println!("{}", all.join(" "));
        }
        // name, type, PIN, flags
        "activate_token" => {
            let kind = some(f[2]).map(|t| std::ffi::CString::new(t).unwrap());
            let pin = some(f[3]).map(str::as_bytes);
            let user = c"compare".as_ptr().cast_mut().cast();
            // SAFETY: the plugin that this is for wants a string.
            show(unsafe { cd.activate_by_token_pin(f[1], kind.as_deref(), pin, user, n32(4)) });
        }
        "flags" => show(cd.persistent_activation_flags().map(|f| format!("{f:#x}"))),
        "set_flags" => show(cd.set_persistent_activation_flags(n32(1))),
        "link" => show(cd.set_keyring_to_link(f[1], some(f[2]), some(f[3]))),
        "restore" => show(cd.header_restore(f[1])),
        "suspend" => show(cd.suspend(f[1])),
        "resume" => show(cd.resume_by_volume_key(f[1], &bytes(f[2]))),
        _ => return false,
    }
    true
}
