//! Damaged headers, see `fuzz-harness`. libcryptsetup has targets for its LUKS2 headers too, `tests/fuzz`.

use std::fs::File;
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;

use sd_basic::log::fuzz_setup_logging;
use sd_basic::memfd_util::memfd_new;
use sd_crypt::hash::Hash;
use sd_crypt::params::CRYPT_ANY_SLOT;

use crate::CryptDevice;
use crate::luks2::metadata::{KEYSLOTS_MAX, Metadata};

const COPY: usize = 16384;
const BINARY: usize = 4096;
const DISK: u64 = 18 << 20;

const SLOT: &str = r#"{"type":"luks2","key_size":64,"af":{"type":"luks1","stripes":4000,"hash":"sha256"},"area":{"type":"raw","offset":"32768","size":"258048","encryption":"aes-xts-plain64","key_size":64},"kdf":{"type":"pbkdf2","hash":"sha256","iterations":1000,"salt":"SDB/O5rOp1BlQJVGWDWzNoaDETm7BQ7+QFR307xA4E4="}}"#;
const DIGEST: &str = r#""type":"pbkdf2","hash":"sha256","iterations":1000,"salt":"AAAA","digest":"qzJQ1yfn1L+DRMfK9nNx0+C/Xnqi5+TyDlGcYBhTqZg=""#;
const CONFIG: &str = r#""json_size":"12288","keyslots_size":"16744448""#;

fn seeds() -> Vec<Vec<u8>> {
    let crypt = r#"{"type":"crypt","offset":"16777216","size":"dynamic","iv_tweak":"0","encryption":"aes-xts-plain64","sector_size":512}"#;
    let tags = crypt.replace(
        "}",
        r#","integrity":{"type":"hmac(sha256)","journal_encryption":"none","journal_integrity":"none","key_size":32}}"#,
    );
    let plain = |segment: &str| {
        format!(
            r#"{{"keyslots":{{"0":{SLOT}}},"tokens":{{"1":{{"type":"luks2-keyring","keyslots":["0"],"key_description":"x"}}}},"segments":{{"0":{segment}}},"digests":{{"0":{{"keyslots":["0"],"segments":["0"],{DIGEST}}}}},"config":{{{CONFIG},"flags":["allow-discards"]}}}}"#
        )
    };
    let reencrypt = r#"{"area":{"offset":"290816","size":"4096","type":"datashift","shift_size":"16777216"},"type":"reencrypt","key_size":1,"mode":"encrypt","direction":"backward","priority":0}"#;
    let linear = |offset: u32, size: u32, flags: &str| {
        format!(r#"{{"type":"linear","offset":"{offset}","size":"{size}"{flags}}}"#)
    };
    let moving = format!(
        r#"{{"keyslots":{{"0":{SLOT},"1":{reencrypt}}},"tokens":{{}},"segments":{{"0":{},"1":{},"2":{}}},"digests":{{"0":{{"keyslots":["0"],"segments":["2"],{DIGEST}}},"1":{{"keyslots":["1"],"segments":[],{DIGEST}}}}},"config":{{{CONFIG},"requirements":{{"mandatory":["online-reencrypt-v2"]}}}}}}"#,
        linear(1_048_576, 1_048_576, ""),
        linear(0, 1_048_576, r#","flags":["backup-previous"]"#),
        crypt.replace('}', r#","flags":["backup-final"]}"#),
    );
    vec![plain(crypt).into(), plain(&tags).into(), moving.into()]
}

/// All that is asked of metadata that have been found to be good
fn look_at(m: &Metadata) {
    let text = m.text();
    let mut area = text.clone().into_bytes();
    area.resize(m.metadata_size() as usize - BINARY, 0);
    let (again, _) = Metadata::parse(&area, m.metadata_size()).unwrap();
    assert_eq!(again.text(), text, "it is not read as it is written");
    let (offset, (size, dynamic)) = (m.data_offset(), m.data_size());
    assert!(dynamic || offset.checked_add(size).is_some());
    let _ = (
        m.default_digest(),
        m.requirements(),
        m.flags(),
        m.active_slots(),
    );
    for slot in 0..KEYSLOTS_MAX {
        let _ = (
            m.slot_status(slot.cast_signed()),
            m.key_size_of_slot(slot),
            m.priority(slot),
        );
        if let Some(area) = m.area(slot) {
            assert!(area.end() <= m.size(), "a slot is outside of the header");
        }
        // Of a slot of another type nobody knows what belongs to it.
        let kind = m.get("keyslots", slot).and_then(|k| k["type"].as_str());
        let mut less = m.clone();
        if matches!(kind, Some("luks2" | "reencrypt")) && less.remove_slot(slot).is_ok() {
            assert_eq!(less.digest_of("keyslots", slot), None);
        }
    }
    let mut more = m.clone();
    if more.set_flags(8).is_ok() {
        assert_eq!(more.flags(), 8);
    }
}

#[test]
#[ignore = "takes long"]
fn fuzz_luks2_json() {
    fuzz_setup_logging();
    fuzz_harness::Target::without_corpus("fuzz-luks2-json")
        .seeds(seeds())
        .max_len(COPY - BINARY)
        .run(|data| {
            let mut area = data.to_vec();
            area.resize(COPY - BINARY, 0);
            if let Ok((m, _)) = Metadata::parse(&area, COPY as u64)
                && crate::luks2::validate::validate(&m, COPY as u64).is_ok()
            {
                look_at(&m);
            }
        });
}

/// The binary part of one copy, for the JSON behind it
fn binary(second: bool, sequence: u64, checksum: bool, json: &[u8]) -> Vec<u8> {
    let mut b = vec![0; COPY];
    let mut put = |at: usize, data: &[u8]| b[at..at + data.len()].copy_from_slice(data);
    put(
        0,
        if second {
            b"SKUL\xba\xbe"
        } else {
            b"LUKS\xba\xbe"
        },
    );
    put(6, &2u16.to_be_bytes());
    put(8, &(COPY as u64).to_be_bytes());
    put(16, &sequence.to_be_bytes());
    put(72, b"sha256");
    put(168, b"0d318174-56b0-4d6e-a324-ac1e7e7d235d");
    put(256, &(if second { COPY as u64 } else { 0 }).to_be_bytes());
    let n = json.len().min(COPY - BINARY);
    put(BINARY, &json[..n]);
    if checksum {
        let sum = Hash::Sha256.digest(&[&b]);
        b[448..480].copy_from_slice(&sum);
    }
    b
}

/// The first byte says what is wrong with which copy. Whatever can be read has to be the same when it is read again, since a damaged copy is
/// repaired.
#[test]
#[ignore = "takes long"]
fn fuzz_luks2_header() {
    fuzz_setup_logging();
    let seeds = seeds().into_iter().flat_map(|s| {
        [0u8, 1, 2, 4].map(|options| {
            let mut seed = vec![options, 0, 0, 0];
            seed.extend(&s);
            seed
        })
    });
    let volume = File::from(memfd_new(Some("volume")).unwrap());
    volume.set_len(DISK).unwrap();
    let path = format!(
        "/proc/self/fd/{}",
        std::os::fd::AsRawFd::as_raw_fd(&volume.as_fd())
    );
    fuzz_harness::Target::without_corpus("fuzz-luks2-header")
        .seeds(seeds)
        .max_len(4 + COPY - BINARY)
        .run(|data| {
            let Some((&[options, at, bit, sequence], json)) = data.split_first_chunk() else {
                return;
            };
            let has = |n: u8| options >> n & 1 != 0;
            let mut both = [false, true].map(|second| {
                let sequence = if second { sequence } else { 3 };
                binary(second, sequence.into(), !has(u8::from(second)), json)
            });
            // One bit more somewhere in the first 512 bytes, before the checksum or after it
            both[usize::from(has(2))][usize::from(at) * 2 + usize::from(has(3))] ^= 1 << (bit & 7);
            volume.write_all_at(&both.concat(), 0).unwrap();
            let load = || {
                let cd = CryptDevice::init(&path)?;
                cd.metadata_locking(false)?;
                cd.load(None)?;
                cd.with_luks2(|l| {
                    look_at(l.metadata());
                    Ok(l.metadata().text())
                })
            };
            if let Ok(text) = load() {
                assert_eq!(load(), Ok(text), "it is not the same any more");
            }
        });
}

#[test]
#[ignore = "takes long"]
fn fuzz_luks1() {
    fuzz_setup_logging();
    let mut seed = crate::luks1::tests::header().to_vec();
    seed.resize(1024, 0);
    let volume = File::from(memfd_new(Some("volume")).unwrap());
    volume.set_len(DISK).unwrap();
    let path = format!(
        "/proc/self/fd/{}",
        std::os::fd::AsRawFd::as_raw_fd(&volume.as_fd())
    );
    fuzz_harness::Target::without_corpus("fuzz-luks1")
        .seeds([seed])
        .max_len(1024)
        .run(|data| {
            let mut header = data.to_vec();
            header.resize(1024, 0);
            volume.write_all_at(&header, 0).unwrap();
            let Ok(cd) = CryptDevice::init(&path) else {
                return;
            };
            if cd.load(None).is_ok() {
                let _ = (
                    cd.uuid(),
                    cd.cipher(),
                    cd.data_offset(),
                    cd.volume_key_size(),
                );
                assert!((-1..9).all(|s| (0..=3).contains(&cd.keyslot_status(s))));
                // Not longer than a round may take: whoever has made the header says how often to hash.
                let iterations = (0..8).map(|i| 208 + 48 * i + 4);
                if iterations.clone().all(|at| header[at..at + 2] == [0, 0])
                    && header[164..166] == [0, 0]
                {
                    let _ = cd.volume_key_get(CRYPT_ANY_SLOT, b"x");
                }
            }
        });
}
