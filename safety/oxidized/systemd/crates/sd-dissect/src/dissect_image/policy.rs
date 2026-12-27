//! The part of `src/shared/image-policy.c` that is about dissected images.

use sd_basic::gpt::PartitionDesignator;
use sd_basic::image_policy::{ImagePolicy, PartitionPolicy, PartitionPolicyFlags as F};

use super::{DissectedImage, VeritySettings};

fn policy_flag_from_fstype(fstype: Option<&str>) -> F {
    match fstype {
        Some("btrfs") => F::BTRFS,
        Some("erofs") => F::EROFS,
        Some("ext4") => F::EXT4,
        Some("f2fs") => F::F2FS,
        Some("squashfs") => F::SQUASHFS,
        Some("vfat") => F::VFAT,
        Some("xfs") => F::XFS,
        _ => F::empty(),
    }
}

/// A policy that only accepts images like this one, for whoever will open it again later.
pub fn image_policy_new_from_dissected(
    image: &DissectedImage,
    verity: Option<&VeritySettings>,
) -> ImagePolicy {
    let policies = PartitionDesignator::ALL.iter().map(|&designator| {
        let p = image.partition(designator);
        let mut flags = F::empty();
        if !p.found {
            flags |= F::ABSENT;
            return PartitionPolicy { designator, flags };
        }
        flags |= match p.fstype.as_deref() {
            Some("crypto_LUKS") => F::ENCRYPTED,
            fstype => policy_flag_from_fstype(fstype),
        };
        if verity.is_none_or(|v| v.designator.is_none_or(|d| d == designator)) {
            if image.verity_sig_ready || verity.is_some_and(|v| !v.root_hash_sig.is_empty()) {
                flags |= F::SIGNED;
            } else if image.verity_ready || verity.is_some_and(|v| !v.root_hash.is_empty()) {
                flags |= F::VERITY;
            }
        }
        if !image.single_file_system {
            flags |= if p.growfs {
                F::GROWFS_ON
            } else {
                F::GROWFS_OFF
            };
            flags |= if p.rw {
                F::READ_ONLY_OFF
            } else {
                F::READ_ONLY_ON
            };
        }
        PartitionPolicy { designator, flags }
    });
    ImagePolicy::new(F::ABSENT, policies.collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sd_basic::image_policy::image_policy_to_string;

    #[test]
    fn pinned_policy() {
        let mut m = DissectedImage::default();
        let root = m.partition_mut(PartitionDesignator::Root);
        root.found = true;
        root.fstype = Some("squashfs".into());
        m.single_file_system = true;
        let policy = |m: &DissectedImage, v: Option<&VeritySettings>| {
            image_policy_to_string(Some(&image_policy_new_from_dissected(m, v)), true)
        };
        assert_eq!(policy(&m, None), "root=squashfs:=absent");

        let mut v = VeritySettings {
            root_hash: vec![1; 32],
            ..Default::default()
        };
        assert_eq!(policy(&m, Some(&v)), "root=verity+squashfs:=absent");
        v.root_hash_sig = vec![1];
        assert_eq!(policy(&m, Some(&v)), "root=signed+squashfs:=absent");
        v.designator = Some(PartitionDesignator::Usr);
        assert_eq!(policy(&m, Some(&v)), "root=squashfs:=absent");

        m.single_file_system = false;
        m.partition_mut(PartitionDesignator::Root).rw = true;
        assert_eq!(
            policy(&m, None),
            "root=read-only-off+growfs-off+squashfs:=absent"
        );
    }
}
