use sd_basic::hexdecoct::hexmem;

use super::*;

const UUID: &str = "0d318174-56b0-4d6e-a324-ac1e7e7d235d";

fn verity(blocks: u64) -> Verity {
    Verity {
        hash_name: "sha256".into(),
        hash_type: 1,
        data_block_size: 4096,
        hash_block_size: 4096,
        data_blocks: blocks,
        salt: vec![0xaa, 0xbb],
        uuid: Some(UUID.into()),
        hash_area_offset: 0,
        has_superblock: true,
        fec: None,
    }
}

fn file(name: &str, size: u64) -> (String, Rc<Device>) {
    let path = std::env::temp_dir().join(format!("test-verity-{}-{name}", std::process::id()));
    std::fs::File::create(&path).unwrap().set_len(size).unwrap();
    let path = path.into_os_string().into_string().unwrap();
    let device = Device::new(&path).unwrap();
    (path, device)
}

/// 64 MiB of zeros: what `veritysetup format --salt aabb` says about them
#[test]
fn as_veritysetup_does_it() {
    let ((data_path, data), (path, hashes)) = (file("data", 64 << 20), file("hashes", 0));
    let v = verity(16384);
    let root = v.create_hashes(&data, &hashes).unwrap();
    v.write_superblock(&hashes).unwrap();
    assert_eq!(
        hexmem(root),
        "fa86c759dbbfb924f2a64a51e7c72710c5ad16bb8c841f888159576810d5877d"
    );
    // The superblock, 129 blocks of hashes, and one that they start with
    assert_eq!(hashes.size(), Ok(532_480));
    let back = Verity::read_superblock(&hashes, 0).unwrap();
    assert_eq!(back.superblock(&hashes), v.superblock(&hashes));
    assert_eq!(back.uuid.as_deref(), Some(UUID));
    assert_eq!(back.salt, [0xaa, 0xbb]);
    assert_eq!(back.hash_start(), 1);
    std::fs::remove_file(data_path).unwrap();
    std::fs::remove_file(path).unwrap();
}

#[test]
fn levels() {
    // 128 hashes of 32 bytes in a block
    assert_eq!(hash_levels(4096, 32, 1, 5), Ok((vec![], 5)));
    assert_eq!(hash_levels(4096, 32, 128, 1), Ok((vec![(1, 1)], 2)));
    assert_eq!(hash_levels(4096, 32, 129, 1), Ok((vec![(2, 2), (1, 1)], 4)));
    assert_eq!(
        hash_levels(4096, 32, 16385, 1),
        Ok((vec![(4, 129), (2, 2), (1, 1)], 133))
    );
    // Hashes of 20 bytes take 32, but only a power of two of them is used.
    assert_eq!(hash_levels(4096, 20, 128, 0), Ok((vec![(0, 1)], 1)));
    for (block, digest, blocks) in [
        (4096, 32, 0),
        (32, 32, 5),
        (4096, 0, 5),
        (4096, 32, u64::MAX),
    ] {
        assert_eq!(
            hash_levels(block, digest, blocks, 0).map(drop),
            Err(Errno::EINVAL)
        );
    }
    assert_eq!(
        hash_levels(4096, 32, 1000, u64::MAX - 3).map(drop),
        Err(Errno::EINVAL)
    );
}

#[test]
fn superblocks_that_are_refused() {
    let (path, device) = file("superblock", 4096);
    let good = verity(100).superblock(&device).unwrap();
    assert!(Verity::parse_superblock(&good, 0).is_ok());
    for (at, value) in [
        (0, 0),     // signature
        (8, 2),     // version
        (12, 2),    // kind of hash
        (32, b'x'), // its name
        (37, b' '), // with something behind it
        (64, 1),    // size of data blocks
        (70, 0xff), // size of hash blocks
        (81, 0x80), // size of the salt
    ] {
        let mut bad = good;
        bad[at] = value;
        assert_eq!(
            Verity::parse_superblock(&bad, 0).map(drop),
            Err(Errno::EINVAL),
            "{at}"
        );
    }
    let mut v = verity(100);
    v.uuid = Some("no".into());
    assert_eq!(v.superblock(&device), Err(Errno::EINVAL));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn block_sizes() {
    for good in [512, 1024, 4096, 512 * 1024] {
        assert!(block_size_is_valid(good));
    }
    for bad in [0, 1, 256, 513, 1536, 1024 * 1024, u32::MAX] {
        assert!(!block_size_is_valid(bad));
    }
}
