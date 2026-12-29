//! `src/shared/dissect-image.c`: what is in a disk image, and how to get at it.

use std::os::fd::OwnedFd;
use std::rc::Rc;

use sd_basic::architecture::Architecture;
use sd_basic::gpt::PartitionDesignator;
use sd_basic::id128::Id128;
use sd_basic::image_policy::ImagePolicy;
use sd_basic::mount_options::MountOptions;
use sd_basic::{Errno, Result};

use crate::loop_util::LoopDevice;

mod decrypt;
mod metadata;
mod mount;
mod mountfsd;
mod policy;
mod probe;
mod settings;

pub use decrypt::*;
pub use metadata::*;
pub use mount::*;
pub use mountfsd::*;
pub use policy::*;
pub use probe::*;
pub use settings::*;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct DissectImageFlags: u32 {
        const DEVICE_READ_ONLY = 1 << 0;
        /// Turn on "discard" on loop devices, if the file system supports it.
        const DISCARD_ON_LOOP = 1 << 1;
        const DISCARD = 1 << 2;
        const DISCARD_ON_CRYPTO = 1 << 3;
        const DISCARD_ANY = Self::DISCARD_ON_LOOP.bits() | Self::DISCARD.bits() | Self::DISCARD_ON_CRYPTO.bits();
        const GPT_ONLY = 1 << 4;
        /// Without a partition table, or with a single generic partition, assume that it is the root.
        const GENERIC_ROOT = 1 << 5;
        /// Mount only root and /usr.
        const MOUNT_ROOT_ONLY = 1 << 6;
        const MOUNT_NON_ROOT_ONLY = 1 << 7;
        const VALIDATE_OS = 1 << 8;
        const VALIDATE_OS_EXT = 1 << 9;
        /// Do not insist that the UUID of /var is derived from the machine ID.
        const RELAX_VAR_CHECK = 1 << 10;
        const FSCK = 1 << 11;
        /// Only recognize images of a single file system.
        const NO_PARTITION_TABLE = 1 << 12;
        /// Reuse a verity device with the same root hash if there is one.
        const VERITY_SHARE = 1 << 13;
        /// Create the mount point if it is missing.
        const MKDIR = 1 << 14;
        /// Accept images with /usr but without root.
        const USR_NO_ROOT = 1 << 15;
        const REQUIRE_ROOT = 1 << 16;
        const MOUNT_READ_ONLY = 1 << 17;
        const READ_ONLY = Self::DEVICE_READ_ONLY.bits() | Self::MOUNT_READ_ONLY.bits();
        const GROWFS = 1 << 18;
        /// Shift UIDs by an ID-mapped mount if the file system has no uid=/gid=.
        const MOUNT_IDMAPPED = 1 << 19;
        /// Create partition devices with `BLKPG_ADD_PARTITION`.
        const ADD_PARTITION_DEVICES = 1 << 20;
        /// Keep the partitions and what they decrypt to open.
        const PIN_PARTITION_DEVICES = 1 << 21;
        const RELAX_EXTENSION_CHECK = 1 << 22;
        /// Prefer the nodes in /dev/disk/by-diskseq/.
        const DISKSEQ_DEVNODE = 1 << 23;
        const ALLOW_EMPTY = 1 << 24;
        /// Mount beneath the present mount and then unmount that, rather than on top.
        const TRY_ATOMIC_MOUNT_EXCHANGE = 1 << 25;
        /// Check signatures with /etc/verity.d/ if the kernel does not accept them.
        const ALLOW_USERSPACE_VERITY = 1 << 26;
        const ALLOW_INTERACTIVE_AUTH = 1 << 27;
        const FOREIGN_UID = 1 << 28;
        const IDENTITY_UID = 1 << 29;
    }
}

#[derive(Debug, Default)]
pub struct DissectedPartition {
    pub found: bool,
    pub ignored: bool,
    pub rw: bool,
    pub growfs: bool,
    /// `None` if the image is a file system without partitions.
    pub partno: Option<u32>,
    pub architecture: Option<Architecture>,
    pub uuid: Id128,
    pub fstype: Option<String>,
    pub node: Option<String>,
    pub label: Option<String>,
    pub decrypted_node: Option<String>,
    pub decrypted_fstype: Option<String>,
    pub mount_options: Option<String>,
    pub mount_node_fd: Option<OwnedFd>,
    pub size: u64,
    pub offset: u64,
    pub gpt_flags: u64,
    pub fsmount_fd: Option<OwnedFd>,
}

pub fn dissected_partition_fstype(m: &DissectedPartition) -> Option<&str> {
    if m.decrypted_node.is_some() {
        m.decrypted_fstype.as_deref()
    } else {
        m.fstype.as_deref()
    }
}

#[derive(Default)]
pub struct DissectedImage {
    pub encrypted: bool,
    /// There is verity data in the image, but it is not necessarily used.
    pub has_verity: bool,
    pub has_verity_sig: bool,
    pub verity_ready: bool,
    pub verity_sig_ready: bool,
    pub single_file_system: bool,
    /// By [`PartitionDesignator`]. These three have to be dropped in this order, as each is in use by the one before.
    pub partitions: [DissectedPartition; PartitionDesignator::COUNT],
    pub decrypted_image: Option<Rc<DecryptedImage>>,
    pub loop_device: Option<Rc<LoopDevice>>,
    pub sector_size: u32,
    pub image_size: u64,
    pub image_name: Option<String>,
    pub image_uuid: Id128,

    // From here on it is what dissected_image_acquire_metadata() found.
    pub hostname: Option<String>,
    pub machine_id: Id128,
    /// This and the following lists alternate between names and values.
    pub machine_info: Vec<String>,
    pub os_release: Vec<String>,
    pub initrd_release: Vec<String>,
    pub confext_release: Vec<String>,
    pub sysext_release: Vec<String>,
    pub has_init_system: Option<bool>,
}

impl DissectedImage {
    pub fn partition(&self, d: PartitionDesignator) -> &DissectedPartition {
        &self.partitions[d as usize]
    }

    pub fn partition_mut(&mut self, d: PartitionDesignator) -> &mut DissectedPartition {
        &mut self.partitions[d as usize]
    }
}

/// How to verify an image, if that is not in the image itself.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct VeritySettings {
    /// Empty if not known.
    pub root_hash: Vec<u8>,
    /// PKCS#7
    pub root_hash_sig: Vec<u8>,
    /// The file with the hashes, if it is not in the image.
    pub data_path: Option<String>,
    /// Root or usr, `None` if not known.
    pub designator: Option<PartitionDesignator>,
}

/// Per partition a glob that its label has to match.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImageFilter {
    pub pattern: [Option<String>; PartitionDesignator::COUNT],
}

/// The os-release fields of the host that an extension is matched against.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtensionReleaseData {
    pub os_release_id: Option<String>,
    pub os_release_id_like: Option<String>,
    pub os_release_version_id: Option<String>,
    pub os_release_sysext_level: Option<String>,
    pub os_release_confext_level: Option<String>,
    pub os_release_extension_scope: Option<String>,
}

/// Complains about the error of one of the functions that dissect, in words.
pub fn dissect_log_error(
    log_level: i32,
    r: Errno,
    name: &str,
    verity: Option<&VeritySettings>,
) -> Errno {
    let reason = match r {
        Errno::ENOPKG => "Couldn't identify a suitable partition table or file system.",
        Errno::ENOMEDIUM => "The image does not pass os-release/extension-release validation.",
        Errno::EADDRNOTAVAIL => "No root/usr partition for specified root/usr hash found.",
        Errno::EREMOTE => "Found root and usr partitions with different architectures",
        Errno::ENOTUNIQ => "Multiple suitable root partitions found in image.",
        Errno::ENXIO => "No suitable root partition found in image.",
        Errno::ENOTBLK => "Image is not a block device.",
        Errno::ERFKILL => "Image does not match image policy.",
        Errno::ENOMSG => "No suitable partitions found.",
        Errno::EUCLEAN => "Partition with ambiguous file system superblock signature found.",
        Errno::EPROTONOSUPPORT => {
            log_full_errno_field!(
                log_level,
                Errno::EPROTONOSUPPORT,
                "Device '{name}' is a loopback block device with partition scanning turned off, please turn it on."
            );
            return r;
        }
        Errno::EBADR => {
            log_full_errno_field!(
                log_level,
                Errno::EBADR,
                "Combining partitioned images (such as '{name}') with external Verity data (such as '{}') not supported. (Consider setting $SYSTEMD_DISSECT_VERITY_SIDECAR=0 to disable automatic discovery of external Verity data.)",
                verity.and_then(|v| v.data_path.as_deref()).unwrap_or("n/a")
            );
            return r;
        }
        _ => return log_full_errno!(log_level, r, "{name}: Cannot dissect image"),
    };
    log_full!(log_level, "{name}: {reason}");
    r
}

pub fn dissect_image_file_and_warn(
    path: &str,
    verity: Option<&VeritySettings>,
    mount_options: Option<&MountOptions>,
    image_policy: Option<&ImagePolicy>,
    filter: Option<&ImageFilter>,
    flags: DissectImageFlags,
) -> Result<DissectedImage> {
    dissect_image_file(path, verity, mount_options, image_policy, filter, flags)
        .map_err(|e| dissect_log_error(sd_basic::log::LOG_ERR, e, path, verity))
}

pub fn dissect_loop_device_and_warn(
    loop_device: &Rc<LoopDevice>,
    verity: Option<&VeritySettings>,
    mount_options: Option<&MountOptions>,
    image_policy: Option<&ImagePolicy>,
    image_filter: Option<&ImageFilter>,
    flags: DissectImageFlags,
) -> Result<DissectedImage> {
    dissect_loop_device(
        loop_device,
        verity,
        mount_options,
        image_policy,
        image_filter,
        flags,
    )
    .map_err(|e| {
        let name = loop_device
            .backing_file
            .as_deref()
            .unwrap_or(&loop_device.node);
        dissect_log_error(sd_basic::log::LOG_ERR, e, name, verity)
    })
}

#[cfg(test)]
#[path = "../tests/dissect_image.rs"]
mod tests;
