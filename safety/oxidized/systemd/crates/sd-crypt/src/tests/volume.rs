use super::*;

fn file(name: &str, content: &[u8]) -> String {
    let path = std::env::temp_dir().join(format!("test-volume-{name}-{}", std::process::id()));
    std::fs::write(&path, content).unwrap();
    path.to_str().unwrap().to_owned()
}

#[test]
fn nothing_on_the_device() {
    let path = file("nothing", &[0; 8192]);
    let cd = CryptDevice::init(&path).unwrap();
    assert_eq!(cd.load(CRYPT_BITLK), Err(Errno::EINVAL));
    assert_eq!(cd.load(None), Err(Errno::EINVAL));
    assert_eq!(cd.load_integrity(0, 0, "crc32c"), Err(Errno::EINVAL));
    assert_eq!(
        (cd.header_type(), cd.uuid(), cd.cipher()),
        (None, None, None)
    );
    assert_eq!(cd.device_name().as_deref(), Some(&path[..]));
    assert_eq!(cd.volume_key_size(), Err(Errno::EINVAL));
    assert_eq!(
        cd.volume_key_get(CRYPT_ANY_SLOT, b"x").err(),
        Some(Errno::EINVAL)
    );
    assert_eq!(cd.verity_has_signature(), Err(Errno::EINVAL));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn hashes_that_were_just_made() {
    let (data, hashes) = (file("data", &[1; 16384]), file("hashes", b""));
    let uuid = "0d318174-56b0-4d6e-a324-ac1e7e7d235d";
    let cd = CryptDevice::init(&hashes).unwrap();
    cd.format_verity(uuid, &data, 4096, 4096, b"salt").unwrap();
    assert_eq!(
        (cd.header_type(), cd.uuid().as_deref()),
        (Some(CRYPT_VERITY), Some(uuid))
    );
    let (_slot, root_hash) = cd.volume_key_get(CRYPT_ANY_SLOT, b"").unwrap();
    assert_eq!((root_hash.len(), cd.volume_key_size()), (32, Ok(32)));

    // The header says all but the root hash.
    let cd = CryptDevice::init_data_device(&hashes, &data).unwrap();
    let params = VerityParams {
        fec_device: None,
        hash_area_offset: 0,
        fec_area_offset: 0,
        fec_roots: 0,
    };
    cd.load_verity(&params, None).unwrap();
    assert_eq!(
        (cd.header_type(), cd.uuid().as_deref()),
        (Some(CRYPT_VERITY), Some(uuid))
    );
    assert_eq!(
        cd.volume_key_get(CRYPT_ANY_SLOT, b"").err(),
        Some(Errno::EINVAL)
    );
    std::fs::remove_file(data).unwrap();
    std::fs::remove_file(hashes).unwrap();
}
