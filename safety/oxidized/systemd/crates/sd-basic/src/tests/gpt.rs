use super::*;

#[test]
fn verity_mappings() {
    for p in PartitionDesignator::ALL.iter().copied() {
        assert_eq!(
            partition_verity_hash_of(p)
                .and_then(partition_verity_hash_to_data)
                .unwrap_or(p),
            p
        );
        assert_eq!(
            partition_verity_sig_of(p)
                .and_then(partition_verity_sig_to_data)
                .unwrap_or(p),
            p
        );
        if let Some(q) = partition_verity_hash_to_data(p) {
            assert_eq!(partition_verity_hash_of(q), Some(p));
        }
        if let Some(q) = partition_verity_sig_to_data(p) {
            assert_eq!(partition_verity_sig_of(q), Some(p));
        }
    }
}

#[test]
fn names_and_uuids_convert_both_ways() {
    for t in GPT_PARTITION_TYPE_TABLE.iter() {
        let found = gpt_partition_type_from_string(t.name.unwrap()).unwrap();
        assert_eq!(
            (found.uuid, found.arch, found.designator),
            (t.uuid, t.arch, t.designator)
        );
        assert_eq!(
            gpt_partition_type_from_string(&t.uuid.to_uuid_string()).unwrap(),
            found
        );
    }
}

#[test]
fn aliases_resolve_to_the_canonical_name() {
    let name = |s: &str| gpt_partition_type_from_string(s).unwrap().name.unwrap();
    assert_eq!(name("root-amd64"), "root-x86-64");
    assert_eq!(name("usr-aarch64-verity"), "usr-arm64-verity");
    assert_eq!(name("root-ppc64el-verity-sig"), "root-ppc64-le-verity-sig");
}

#[test]
fn architectures_can_be_overridden() {
    let x86 = gpt_partition_type_from_string("root-x86-64").unwrap();
    assert_eq!(
        gpt_partition_type_override_architecture(x86, Arm64).name,
        Some("root-arm64")
    );
    let esp = gpt_partition_type_from_string("esp").unwrap();
    assert_eq!(gpt_partition_type_override_architecture(esp, Arm64), esp);
}

#[test]
fn labels_are_limited_in_utf16_units() {
    assert!(gpt_partition_label_valid(&"a".repeat(36)));
    assert!(!gpt_partition_label_valid(&"a".repeat(37)));
    assert!(!gpt_partition_label_valid(&"🐱".repeat(19)));
}

#[test]
fn probing_finds_the_sector_size() {
    use crate::Errno;
    use std::os::fd::AsFd;
    let image = |sizes: &[usize]| {
        let mut b = vec![0u8; 64 * 1024];
        for size in sizes {
            let h = &mut b[*size..*size + 92];
            h[..8].copy_from_slice(b"EFI PART");
            h[8..12].copy_from_slice(&0x10000u32.to_le_bytes());
            h[12..16].copy_from_slice(&92u32.to_le_bytes());
            h[24..32].copy_from_slice(&1u64.to_le_bytes());
            h[72..80].copy_from_slice(&2u64.to_le_bytes());
            h[80..84].copy_from_slice(&4u32.to_le_bytes());
            h[84..88].copy_from_slice(&128u32.to_le_bytes());
            b[2 * size] = 0xab;
        }
        crate::memfd_util::memfd_new_and_seal(Some("gpt"), &b).unwrap()
    };
    for size in [512, 1024, 2048, 4096] {
        let fd = image(&[size]);
        let (found, header) = gpt_probe(fd.as_fd()).unwrap().unwrap();
        assert_eq!(found, size as u32);
        let entries = gpt_read_entries(fd.as_fd(), found, &header).unwrap();
        assert_eq!((entries.len(), entries[0]), (512, 0xab));
        let bad = GptHeader {
            number_of_partition_entries: 0,
            ..header
        };
        assert_eq!(
            gpt_read_entries(fd.as_fd(), found, &bad),
            Err(Errno::EBADMSG)
        );
        let bad = GptHeader {
            partition_entry_lba: u64::MAX,
            ..header
        };
        assert_eq!(
            gpt_read_entries(fd.as_fd(), found, &bad),
            Err(Errno::EBADMSG)
        );
    }
    assert_eq!(gpt_probe(image(&[]).as_fd()), Ok(None));
    assert_eq!(gpt_probe(image(&[512, 4096]).as_fd()), Err(Errno::ENOTUNIQ));
}
