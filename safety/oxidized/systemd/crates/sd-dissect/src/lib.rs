//! Disk images: attaching them to loop devices, finding out what is in them, verifying and
//! mounting them. Also what goes with them: extension images, `.mstack/` directories, and the
//! services that do the privileged part on behalf of unprivileged clients.
//!
//! One module per file of upstream's `src/shared`. sd-blkid is what upstream has libblkid for.

#[macro_use]
extern crate sd_basic;

pub mod blockdev_list;
pub mod blockdev_util;
pub mod crypto_util;
pub mod dissect_image;
pub mod dm_util;
pub mod extension_util;
pub mod factory_reset;
pub mod fdisk_util;
pub mod loop_util;
pub mod mstack;
pub mod nsresource;
pub mod reread_partition_table;
pub mod resize_fs;
