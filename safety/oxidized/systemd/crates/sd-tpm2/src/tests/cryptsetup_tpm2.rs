//! These need libcryptsetup and a TPM: tokens in the header of a volume in a file, which are sealed as
//! systemd-cryptenroll does it.

use std::ptr::null_mut;

use sd_shared::crypto_util::Argon2IdParameters;
use sd_shared::cryptsetup_util::cryptsetup_add_token_json;

use super::*;
use crate::tss::*;

struct Volume {
    path: String,
    cd: CryptDevice,
    key: Erased,
}

impl Drop for Volume {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn volume(name: &str) -> Volume {
    let path = std::env::temp_dir().join(format!(
        "test-cryptsetup-tpm2-{}-{name}",
        std::process::id()
    ));
    std::fs::File::create(&path)
        .unwrap()
        .set_len(20 << 20)
        .unwrap();
    let path = path.into_os_string().into_string().unwrap();
    let cd = CryptDevice::init(&path).unwrap();
    // SAFETY: the context and all strings are valid.
    let r = unsafe {
        let f = cd.library().crypt_format;
        let (cipher, mode) = (c"aes".as_ptr(), c"xts-plain64".as_ptr());
        f(
            cd.as_ptr(),
            CRYPT_LUKS2.as_ptr(),
            cipher,
            mode,
            std::ptr::null(),
            std::ptr::null(),
            64,
            null_mut(),
        )
    };
    assert_eq!(r, 0);
    cd.set_minimal_pbkdf().unwrap();
    let (_, key) = cd.volume_key_get(-1, b"").unwrap();
    Volume { path, cd, key }
}

fn device() -> String {
    std::env::var("SYSTEMD_TPM2_DEVICE_TEST").expect("no TPM to test with")
}

/// Seals with these PCRs and this PIN, and adds a slot and a token for it. Returns the secret.
fn enroll(v: &Volume, pcr_mask: u32, pin: Option<(&str, Option<Argon2IdParameters>)>) -> Erased {
    let c = tpm2_context_new(Some(&device())).unwrap();
    let mut token = Tpm2Luks2 {
        hash_pcr_mask: pcr_mask,
        pcr_bank: TPM2_ALG_SHA256,
        ..Default::default()
    };
    let mut tpm_pin = None;
    let mut key1 = None;
    if let Some((pin, argon2id)) = pin {
        token.flags |= TPM2Flags::USE_PIN;
        token.flags.set(TPM2Flags::USE_ARGON2ID, argon2id.is_some());
        token.argon2id_params = argon2id.unwrap_or_default();
        token.salt = vec![7; 32];
        let (p, k) = derive_pin(&token, Erased::from(pin.as_bytes().to_vec())).unwrap();
        tpm_pin = Some(String::from_utf8(p.to_vec()).unwrap());
        key1 = k;
    }
    let selection = tpm2_tpml_pcr_selection_from_mask(pcr_mask, TPM2_ALG_SHA256);
    let values = tpm2_pcr_read(&c, &selection).unwrap();
    let mut policy = vec![0; 32];
    tpm2_calculate_sealing_policy(&values, None, None, pin.is_some(), None, &mut policy).unwrap();
    let sealed = tpm2_seal(&c, 0, &[policy.clone()], tpm_pin.as_deref()).unwrap();
    let secret = volume_key(key1.as_ref(), sealed.secret).unwrap();

    token.keyslot =
        v.cd.keyslot_add_by_volume_key(-1, &v.key, base64mem(&*secret).as_bytes())
            .unwrap();
    token.blobs = sealed.blobs;
    token.policy_hash = vec![policy];
    token.srk = sealed.srk;
    token.primary_alg = sealed.primary_alg;
    cryptsetup_add_token_json(&v.cd, &tpm2_make_luks2_json(&token).unwrap()).unwrap();
    secret
}

#[test]
#[ignore = "needs a TPM"]
fn tokens_are_found_and_unlock() {
    let v = volume("tokens");
    let params = Argon2IdParameters {
        memcost_bytes: 1 << 20,
        iterations: 2,
        lanes: 1,
    };
    let secrets = [
        enroll(&v, 0, None),
        enroll(&v, 1 << 7, None),
        enroll(&v, 1 << 7 | 1 << 8, Some(("1234", None))),
        enroll(&v, 0, Some(("1234", Some(params)))),
    ];

    let device = device();
    for (i, secret) in secrets.iter().enumerate() {
        let (n, token) = find_tpm2_auto_data(&v.cd, None, i as i32).unwrap();
        assert_eq!((n, token.keyslot), (i as i32, i as i32));
        let r = AcquireTpm2Key {
            volume_name: "test",
            device: Some(&device),
            token: &token,
            signature_path: None,
            pcrlock_path: None,
            key_file: None,
            ask_pin: AskPin {
                flags: AskPasswordFlags::HEADLESS,
                ..Default::default()
            },
        };
        let plugin = |pin| acquire_luks2_key(Some(&device), &token, None, None, pin);
        if i < 2 {
            assert_eq!(acquire_tpm2_key(&r).as_ref(), Ok(secret));
            assert_eq!(plugin(None).as_ref(), Ok(secret));
            // A token may not say all of it.
            let without_hash = Tpm2Luks2 {
                policy_hash: Vec::new(),
                ..token.clone()
            };
            assert_eq!(
                acquire_luks2_key(Some(&device), &without_hash, None, None, None).as_ref(),
                Ok(secret)
            );
            let other = Tpm2Luks2 {
                hash_pcr_mask: 1 << 3,
                ..token.clone()
            };
            assert_eq!(
                acquire_luks2_key(Some(&device), &other, None, None, None),
                Err(Errno::EPERM)
            );
        } else {
            assert_eq!(acquire_tpm2_key(&r), Err(Errno::ENOPKG));
            assert_eq!(plugin(None), Err(Errno::ENOANO));
            assert_eq!(plugin(Some("1234")).as_ref(), Ok(secret));
        }
        let (slot, _) =
            v.cd.volume_key_get(-1, base64mem(&**secret).as_bytes())
                .unwrap();
        assert_eq!(slot, i as i32);
    }
    assert_eq!(find_tpm2_auto_data(&v.cd, Some(1 << 7), 0).unwrap().0, 1);
    assert_eq!(
        find_tpm2_auto_data(&v.cd, Some(1 << 9), 0).err(),
        Some(Errno::ENXIO)
    );
    assert_eq!(
        find_tpm2_auto_data(&v.cd, None, 4).err(),
        Some(Errno::ENXIO)
    );

    // The sealed key can be in a file as well.
    let (_, mut token) = find_tpm2_auto_data(&v.cd, None, 0).unwrap();
    let file = format!("{}.key", v.path);
    std::fs::write(&file, [b"xyz", token.blobs[0].as_slice()].concat()).unwrap();
    token.blobs.clear();
    let r = AcquireTpm2Key {
        volume_name: "test",
        device: Some(&device),
        token: &token,
        signature_path: None,
        pcrlock_path: None,
        key_file: Some(KeyFile {
            path: &file,
            offset: 3,
            size: 0,
        }),
        ask_pin: AskPin::default(),
    };
    assert_eq!(acquire_tpm2_key(&r).as_ref(), Ok(&secrets[0]));
    std::fs::remove_file(file).unwrap();
}
