//! Upstream has no unit tests for repart.c. The numbers and IDs here come from runs of its program.

use super::allocate::{calculate_verity_hash_size, scale_by_weight};
use super::config::subvolume_flags_from_string;
use super::table::derive_uuid;
use super::types::*;
use sd_basic::btrfs_util::BtrfsSubvolFlags;
use sd_basic::gpt::gpt_partition_type_from_string;
use sd_basic::id128::Id128;
use sd_basic::{Errno, Result};

const SEED: Id128 = Id128::make("0f0a2c5bd8be4f3d8b1d1c2a7ce8a801");
const GIB: u64 = 1024 * U64_MB;

#[test]
fn verity_hash_sizes() {
    for (data, size) in [
        (GIB, 8_462_336),
        (10 * GIB, 84_557_824),
        (1024 * GIB, 8_657_575_936),
    ] {
        assert_eq!(calculate_verity_hash_size(data, 4096, 4096), Ok(size));
    }
    // This one is shown rounded up to the grain.
    let size = calculate_verity_hash_size(GIB, 512, 4096).unwrap();
    assert_eq!(round_up_size(size, 4096), 8_949_760);
    // One block needs no tree, just a root and the superblock.
    assert_eq!(calculate_verity_hash_size(4096, 4096, 4096), Ok(2 * 4096));
    assert_eq!(
        calculate_verity_hash_size(u64::MAX, 4096, 512),
        Err(Errno::EOVERFLOW)
    );
}

#[test]
fn shares_never_exceed_the_whole() {
    assert_eq!(scale_by_weight(100, 0, 0), 0);
    assert_eq!(scale_by_weight(100, 7, 7), 100);
    assert_eq!(scale_by_weight(100, 1, 3), 33);
    for value in [1, 4096, u64::MAX / 3, u64::MAX] {
        for weights in [[1, 2, 3], [1000, 1000, 1], [1_000_000, 999_999, 1_000_000]] {
            let sum = weights.iter().sum();
            let shares = weights.map(|w| u128::from(scale_by_weight(value, w, sum)));
            assert!(shares.iter().sum::<u128>() <= u128::from(value));
        }
    }
}

#[test]
fn rounding() {
    assert_eq!(round_up_size(1, 4096), 4096);
    assert_eq!(round_up_size(4096, 4096), 4096);
    assert_eq!(round_up_size(u64::MAX, 4096), u64::MAX);
    assert_eq!(round_down_size(8191, 4096), 4096);
}

/// First partition of its type, whose UUID is what that of the file system is derived from.
#[test]
fn uuids_follow_from_the_seed() -> Result {
    let mut context = Context::new(&[], EmptyMode::Create, true, SEED);
    let mut p = Partition::new();
    p.type_ = gpt_partition_type_from_string("linux-generic")?;
    p.definition_path = Some("10-a.conf".into());
    let id = context.append(p);
    context.context_acquire_partition_uuids_and_labels();

    let p = &context.partitions[id];
    assert_eq!(
        p.fs_uuid.to_uuid_string(),
        "f2fcdf80-1524-484c-9d72-3c083d99241c"
    );
    assert_eq!(p.fs_uuid, derive_uuid(p.new_uuid, "file-system-uuid"));
    assert_eq!(p.new_label.as_deref(), Some("linux-generic"));
    Ok(())
}

#[test]
fn labels_of_the_same_type_are_numbered() -> Result {
    let mut context = Context::new(&[], EmptyMode::Create, true, SEED);
    for _ in 0..3 {
        let mut p = Partition::new();
        p.type_ = gpt_partition_type_from_string("home")?;
        p.definition_path = Some("x.conf".into());
        context.append(p);
    }
    context.context_acquire_partition_uuids_and_labels();
    let labels: Vec<_> = context
        .iter()
        .map(|p| p.new_label.clone().unwrap())
        .collect();
    assert_eq!(labels, ["home", "home-2", "home-3"]);
    let mut uuids: Vec<_> = context.iter().map(|p| p.new_uuid).collect();
    uuids.sort();
    uuids.dedup();
    assert_eq!(uuids.len(), 3);
    Ok(())
}

#[test]
fn files_that_are_not_ours_survive() {
    let dir = sd_basic::tmpfile_util::mkdtemp_malloc(None).unwrap();
    let (theirs, ours) = (format!("{dir}/theirs"), format!("{dir}/ours"));
    for (path, is_ours) in [(&theirs, false), (&ours, true)] {
        std::fs::write(path, "x").unwrap();
        let mut p = Partition::new();
        p.split_path = Some(path.clone());
        p.split_path_is_our_file.set(is_ours);
    }
    assert!(std::fs::exists(&theirs).unwrap());
    assert!(!std::fs::exists(&ours).unwrap());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn subvolume_flags() {
    assert_eq!(
        subvolume_flags_from_string("ro,nodatacow"),
        Ok(BtrfsSubvolFlags::RO | BtrfsSubvolFlags::NODATACOW)
    );
    assert_eq!(subvolume_flags_from_string("rw"), Err(Errno::EBADRQC));
}

#[test]
fn volume_labels_fit_into_the_superblock() {
    let mut p = Partition::new();
    p.new_label = Some("root".into());
    assert_eq!(p.volume_label().as_deref(), Ok("luks-root"));
    p.new_label = Some("ä".repeat(36));
    assert_eq!(p.volume_label(), Err(Errno::ENAMETOOLONG));
    p.new_volume_label = Some("short".into());
    assert_eq!(p.volume_label().as_deref(), Ok("short"));
}
