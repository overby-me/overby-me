use super::*;

/// Its two names below were computed with the `dgst` and `kdf` commands of openssl.
fn raw_key() -> Vec<u8> {
    (0..64).collect()
}

const DESCRIPTOR: KeyDescriptor = [0x04, 0x33, 0x4e, 0x23, 0x05, 0x7a, 0x6e, 0x2d];
const IDENTIFIER: KeyIdentifier = [
    0x86, 0x99, 0xc2, 0xc5, 0x37, 0x07, 0x40, 0x5d, 0xa5, 0xab, 0xa5, 0xae, 0x4d, 0x85, 0x83, 0xc0,
];

fn available() -> bool {
    let r = dlopen_libcrypto(sd_basic::log::LOG_DEBUG);
    if r.is_err() {
        eprintln!("libcrypto is not available, nothing tested");
    }
    r.is_ok()
}

#[test]
fn names_of_keys() {
    if !available() {
        return;
    }
    assert_eq!(
        compute_fscrypt_key_descriptor_v1(&raw_key()),
        Ok(DESCRIPTOR)
    );
    assert_eq!(
        compute_fscrypt_key_identifier_v2(&raw_key()),
        Ok(IDENTIFIER)
    );
    let spec = FscryptKeySpecifier::Identifier(IDENTIFIER);
    assert_eq!(fscrypt_key_spec_matches(&spec, &raw_key()), Ok(true));
    assert_eq!(fscrypt_key_spec_matches(&spec, &[1; 64]), Ok(false));
}

#[test]
fn slot_round_trip() {
    if !available() {
        return;
    }
    let slot = fscrypt_slot_encrypt(&raw_key(), "sesame").unwrap();
    let parts: Vec<&str> = slot.split(':').collect();
    assert_eq!(parts[..2], ["$v2", "600000"]);
    assert_eq!(
        parts[2..].iter().map(|p| p.len()).collect::<Vec<_>>(),
        [88, 16, 88, 24]
    );

    let spec = FscryptKeySpecifier::Identifier(IDENTIFIER);
    let key = fscrypt_slot_try_one("sesame", slot.as_bytes(), &spec).unwrap();
    assert_eq!(&key[..], raw_key());
    let wrong =
        |password, spec| fscrypt_slot_try_one(password, slot.as_bytes(), spec).map(|k| k.to_vec());
    assert_eq!(wrong("mellon", &spec), Err(Errno::ENOANO));
    // The password is right, but the directory has another key.
    assert_eq!(
        wrong("sesame", &FscryptKeySpecifier::Identifier([0; 16])),
        Err(Errno::ENOANO)
    );
}

/// Made with the `kdf` and `enc` commands of openssl.
/// Slot and policy of a home that systemd-homework 262.2 made.
#[test]
fn slot_made_by_upstream() {
    if !available() {
        return;
    }
    let slot = b"$v2:600000:DzlmrWBiJSXvqTD3jBEItIRauEa44o1snY1d0p3Pfl8ix7ZY/zdnDPNPoLQN7NEUGHi2gV2LxluBf6n8HTBg7w==\
        :MjAfuEdo/IJdB7vo\
        :XBJGV/79S5jsf910NEuESt8CbYdF3AliFazZzcil3egbXE6iN4iBvdoOOgaqQiSfMIDDOpp9VAr1SEjN6Azo3g==\
        :vImsLlzqzTet5neBkNZw9g==";
    let identifier = 0x0863_bdef_ab18_1225_9b37_071a_423c_331f_u128.to_be_bytes();
    let spec = FscryptKeySpecifier::Identifier(identifier);
    let key = fscrypt_slot_try_one("xEhErW0ndafV4s", slot, &spec).unwrap();
    assert_eq!(key.len(), 64);
    let r = fscrypt_slot_try_one("yPN4N0fYNKUkOq", slot, &spec).map(|k| k.to_vec());
    assert_eq!(r, Err(Errno::ENOANO));
}

#[test]
fn legacy_slot() {
    if !available() {
        return;
    }
    let slot = b"AAECAwQFBgcICQoLDA0ODw==:yFPm4PKxHyyIK2mQi1/ymWPMXpTf24eV2HQxYv+snISl5zUCllx26lcpT+O8jOIXe2RTICnWy7IcimsRm6o0IA==";
    let spec = FscryptKeySpecifier::Descriptor(DESCRIPTOR);
    assert_eq!(
        &fscrypt_slot_try_one("sesame", slot, &spec).unwrap()[..],
        raw_key()
    );
    let r = fscrypt_slot_try_one("mellon", slot, &spec).map(|k| k.to_vec());
    assert_eq!(r, Err(Errno::ENOANO));
}

#[test]
fn malformed_slots() {
    let spec = FscryptKeySpecifier::default();
    let r = |slot: &[u8]| fscrypt_slot_try_one("", slot, &spec).map(|k| k.to_vec());
    let good = "$v2:1:AAAA:AAAAAAAAAAAAAAAA:AAAA:AAAAAAAAAAAAAAAAAAAAAA==";
    assert!(SlotV2::parse(&good.as_bytes()[4..]).is_ok());
    for bad in [
        "no separator",
        "?:AAAA",
        "$v2:",
        "$v2:1:AAAA:AAAAAAAAAAAAAAAA:AAAA",
        "$v2:0:AAAA:AAAAAAAAAAAAAAAA:AAAA:AAAAAAAAAAAAAAAAAAAAAA==",
        "$v2:2147483648:AAAA:AAAAAAAAAAAAAAAA:AAAA:AAAAAAAAAAAAAAAAAAAAAA==",
        "$v2:1::AAAAAAAAAAAAAAAA:AAAA:AAAAAAAAAAAAAAAAAAAAAA==",
        "$v2:1:AAAA:AAAA:AAAA:AAAAAAAAAAAAAAAAAAAAAA==",
        "$v2:1:AAAA:AAAAAAAAAAAAAAAA::AAAAAAAAAAAAAAAAAAAAAA==",
        "$v2:1:AAAA:AAAAAAAAAAAAAAAA:AAAA:AAAA",
        "$v2:1:AAAA:AAAAAAAAAAAAAAAA:AAAA:AAAAAAAAAAAAAAAAAAAAAA==\0",
    ] {
        assert_eq!(r(bad.as_bytes()), Err(Errno::EINVAL), "{bad}");
    }
}

#[test]
fn slot_numbers() {
    assert_eq!(slot_nr("trusted.fscrypt_slot0"), Some(0));
    assert_eq!(slot_nr("trusted.fscrypt_slot17"), Some(17));
    assert_eq!(slot_nr("trusted.fscrypt_slot"), None);
    assert_eq!(slot_nr("trusted.fscrypt_slotx"), None);
    assert_eq!(slot_nr("user.fscrypt_slot1"), None);
}

#[test]
fn key_payload() {
    let p = fscrypt_key_payload(&raw_key());
    assert_eq!(p.len(), 72);
    assert_eq!(p[..4], [0; 4]);
    assert_eq!(p[4..68], raw_key());
    assert_eq!(p[68..], 64_u32.to_ne_bytes());
}
