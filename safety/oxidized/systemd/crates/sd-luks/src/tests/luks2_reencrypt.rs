use super::*;
use crate::CryptDevice;
use crate::device::tests::{File, writes_of};
use crate::pbkdf::PbkdfKind;
use sd_crypt::cipher::CipherSpec;
use sd_crypt::params::*;

const MIB: u64 = 1 << 20;
const PASSPHRASE: &[u8] = b"pass";

fn pattern(size: u64) -> Vec<u8> {
    (0..size as u32 / 4)
        .flat_map(|i| i.wrapping_mul(2_654_435_761).to_le_bytes())
        .collect()
}

fn new_key() -> Luks2NewKey<'static> {
    Luks2NewKey {
        uuid: "0d318174-56b0-4d6e-a324-ac1e7e7d235d",
        volume_key_size: 64,
        sector_size: 4096,
        label: "",
        data_device: None,
        integrity: None,
    }
}

/// What systemd-repart does with a partition whose end is free, up to the data. Returns `None` if the kernel does not encrypt for us.
fn prepare(name: &str, size: u64) -> Option<(File, CryptDevice)> {
    let disk = File::new(&format!("{name}-disk"), size);
    disk.device().write_at(&pattern(size - 2 * MIB), 0).unwrap();
    let header = File::new(&format!("{name}-header"), 4096);
    let cd = CryptDevice::init(&header.0).unwrap();
    cd.set_data_offset(MIB / 512).unwrap();
    let new = new_key();
    cd.set_pbkdf_type(&PbkdfType {
        iterations: 1000,
        flags: CRYPT_PBKDF_NO_BENCHMARK,
        ..Pbkdf::defaults(PbkdfKind::Pbkdf2)
    })
    .unwrap();
    cd.format_luks2_new_key(&Luks2NewKey {
        data_device: Some(&disk.0),
        ..new
    })
    .unwrap();
    cd.keyslot_add_by_own_volume_key(64, PASSPHRASE).unwrap();
    match cd.reencrypt_init_encrypt(PASSPHRASE, &new, MIB / 512, true) {
        Err(Errno::ENOTSUP) => {
            println!("no kernel that encrypts for us, nothing tested");
            return None;
        }
        r => r.unwrap(),
    }
    drop(cd);
    let cd = CryptDevice::init(&disk.0).unwrap();
    cd.header_restore(&header.0).unwrap();
    // The lock for this is in a directory of root.
    cd.with_luks2(|l| {
        l.locking = false;
        Ok(())
    })
    .unwrap();
    Some((disk, cd))
}

/// The data of the volume
fn decrypted(disk: &File, size: u64) -> Vec<u8> {
    let cd = CryptDevice::init(&disk.0).unwrap();
    cd.load(CRYPT_LUKS2).unwrap();
    let (_, key) = cd.volume_key_get(CRYPT_ANY_SLOT, PASSPHRASE).unwrap();
    let spec = CipherSpec::new("aes", "xts-plain64");
    let encryption = Encryption {
        cipher: &spec,
        key: &key,
        sector_size: 4096,
    };
    let mut data = vec![0; size as usize];
    let storage = Storage::open(&disk.device(), MIB, size, encryption).unwrap();
    storage.read(&mut data, 0).unwrap();
    data
}

#[test]
fn all_of_it() {
    // One piece, less than one, some and something left over
    for size in [3 * MIB, 2 * MIB + 8192, 7 * MIB, 6 * MIB + 12288] {
        let Some((disk, cd)) = prepare(&format!("all-{size}"), size) else {
            return;
        };
        cd.reencrypt_init_encrypt(PASSPHRASE, &new_key(), MIB / 512, false)
            .unwrap();
        cd.reencrypt_run().unwrap();
        assert_eq!(
            cd.reencrypt_run(),
            Err(Errno::EINVAL),
            "there is nothing to go on with"
        );
        let plain = pattern(size - 2 * MIB);
        assert!(decrypted(&disk, size - 2 * MIB) == plain, "{size}");
        cd.with_luks2(|l| {
            let m = l.metadata();
            assert_eq!(m.reencryption(), Status::None);
            assert_eq!(m.all("segments").count(), 1);
            assert_eq!(m.all("keyslots").count(), 1);
            assert_eq!((m.data_offset(), m.data_size()), (MIB, (0, true)));
            assert_eq!(m.requirements(), Requirements::NONE);
            Ok(())
        })
        .unwrap();
        // Nothing is left of the data in clear.
        let mut disk_now = vec![0; size as usize];
        disk.device().read_at(&mut disk_now, 0).unwrap();
        assert!(
            !disk_now
                .chunks(512)
                .any(|c| plain.chunks(512).any(|p| p == c && p.len() == 512))
        );
    }
}

/// A power failure after any write: the header on the disk is valid, and it says of which parts of the data are encrypted what is true.
#[test]
fn interrupted_anywhere() {
    let size = 5 * MIB + 4096;
    let Some((disk, cd)) = prepare("crash", size) else {
        return;
    };
    let device = disk.device();
    let mut now = vec![0; size as usize];
    device.read_at(&mut now, 0).unwrap();
    cd.reencrypt_init_encrypt(PASSPHRASE, &new_key(), MIB / 512, false)
        .unwrap();
    let (r, writes) = writes_of(|| cd.reencrypt_run());
    r.unwrap();
    let plain = pattern(size - 2 * MIB);
    let copy = File::new("crash-copy", size);
    let copy_device = copy.device();
    let mut states = std::collections::BTreeMap::new();
    for (data, offset) in &writes {
        let at = *offset as usize;
        now[at..at + data.len()].copy_from_slice(data);
        copy_device.write_at(&now, 0).unwrap();
        let cd = CryptDevice::init(&copy.0).unwrap();
        cd.load(CRYPT_LUKS2).unwrap();
        let (_, key) = cd.volume_key_get(CRYPT_ANY_SLOT, PASSPHRASE).unwrap();
        let spec = CipherSpec::new("aes", "xts-plain64");
        cd.with_luks2(|l| {
            let m = l.metadata();
            *states.entry(format!("{:?}", m.reencryption())).or_insert(0) += 1;
            let mut start = 0;
            for (_, s) in m.segments() {
                let left = plain.len() as u64 - start;
                let size = s.size().unwrap_or(left).min(left);
                let mut found = vec![0; size as usize];
                if s.kind() == "linear" {
                    copy_device.read_at(&mut found, s.offset())?;
                } else {
                    let encryption = Encryption {
                        cipher: &spec,
                        key: &key,
                        sector_size: 4096,
                    };
                    let whole = size.next_multiple_of(4096);
                    let storage = Storage::open(&copy_device, MIB, MIB * 8, encryption)?;
                    found.resize(whole as usize, 0);
                    storage.read(&mut found, s.offset() - MIB)?;
                    found.truncate(size as usize);
                }
                // The piece that was just being encrypted is known to be in between, and is still where it was before.
                if !s.has_flag(HOT) {
                    let wanted = &plain[start as usize..][..size as usize];
                    assert!(found == wanted, "{:?} at {start}", s.kind());
                }
                start += size;
            }
            assert_eq!(start, plain.len() as u64);
            Ok(())
        })
        .unwrap();
    }
    assert!(
        states.len() == 3 && states.values().all(|n| *n > 1),
        "{states:?}"
    );
}

#[test]
fn what_is_refused() {
    let Some((disk, cd)) = prepare("refused", 4 * MIB) else {
        return;
    };
    let resume = |passphrase: &[u8], shift: u64| {
        cd.reencrypt_init_encrypt(passphrase, &new_key(), shift / 512, false)
    };
    assert_eq!(resume(b"wrong", MIB), Err(Errno::EPERM));
    assert_eq!(resume(PASSPHRASE, 2 * MIB), Err(Errno::ENOTSUP));
    let again = cd.reencrypt_init_encrypt(PASSPHRASE, &new_key(), MIB / 512, true);
    assert_eq!(again, Err(Errno::EBUSY));
    // Whoever changes the description of the reencryption needs the key for its digest.
    cd.with_luks2(|l| {
        l.change(|m| {
            let (id, old) = m.segment_by_flag(OLD).ok_or(Errno::EINVAL)?;
            let mut old = Value::Object(old.0.clone());
            old["offset"] = Value::from("4096");
            m.insert("segments", id, old)
        })
    })
    .unwrap();
    assert_eq!(resume(PASSPHRASE, MIB), Err(Errno::EPERM));
    drop(disk);
}
