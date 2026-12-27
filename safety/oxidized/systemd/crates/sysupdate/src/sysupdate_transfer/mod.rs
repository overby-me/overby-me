//! `src/sysupdate/sysupdate-transfer.c`: what is updated from where to where.
//!
//! A transfer has no reference to its context, the functions get what they need of it.

mod acquire;
mod callout;
mod definition;
mod vacuum;

pub use acquire::{
    transfer_acquire_instance, transfer_compute_temporary_paths, transfer_install_instance,
    transfer_process_partial_and_pending_instance,
};
pub use callout::TransferProgress;
pub use definition::{transfer_read_definition, transfer_resolve_paths};
pub use vacuum::transfer_vacuum;

use sd_basic::id128::Id128;

use crate::sysupdate_partition::{PartitionChange, PartitionInfo};
use crate::sysupdate_resource::{Resource, ResourceSide, ResourceType};

pub struct Transfer {
    pub id: String,

    pub min_version: Option<String>,
    pub protected_versions: Vec<String>,
    pub current_symlink: Option<String>,
    pub verify: bool,

    pub features: Vec<String>,
    pub requisite_features: Vec<String>,
    pub enabled: bool,

    pub source: Resource,
    pub target: Resource,

    pub instances_max: u64,
    pub remove_temporary: bool,

    pub changelog: Vec<String>,
    pub appstream: Vec<String>,

    // Override attributes of the source. `u64::MAX` means not set.
    pub partition_uuid: Option<Id128>,
    pub partition_flags: Option<u64>,
    pub mode: Option<libc::mode_t>,
    pub tries_left: u64,
    pub tries_done: u64,
    pub no_auto: Option<bool>,
    pub read_only: Option<bool>,
    pub growfs: Option<bool>,
    /// Whether to fill up the rest of the partition.
    pub zero_fill: Option<bool>,

    // Where a new file, directory or subvolume is while it is written, when it is complete, and in the end.
    pub temporary_partial_path: Option<String>,
    pub temporary_pending_path: Option<String>,
    pub final_path: Option<String>,
    /// As determined from the source and `read_only`.
    pub install_read_only: Option<bool>,

    // The same for a partition.
    pub partition_info: PartitionInfo,
    pub partition_change: PartitionChange,
    pub final_partition_label: Option<String>,
    /// The partition type tells about the state, not the label, which has no space for that.
    pub partition_type_partial: Id128,
    pub partition_type_pending: Id128,
}

impl Transfer {
    /// `transfer_new()`. The types of the resources are not valid before the definition is read.
    pub fn new() -> Self {
        Self {
            id: String::new(),
            min_version: None,
            protected_versions: Vec::new(),
            current_symlink: None,
            verify: true,
            features: Vec::new(),
            requisite_features: Vec::new(),
            enabled: false,
            source: Resource::new(ResourceSide::Source, ResourceType::RegularFile),
            target: Resource::new(ResourceSide::Target, ResourceType::RegularFile),
            instances_max: 0,
            remove_temporary: true,
            changelog: Vec::new(),
            appstream: Vec::new(),
            partition_uuid: None,
            partition_flags: None,
            mode: None,
            tries_left: u64::MAX,
            tries_done: u64::MAX,
            no_auto: None,
            read_only: None,
            growfs: None,
            zero_fill: None,
            temporary_partial_path: None,
            temporary_pending_path: None,
            final_path: None,
            install_read_only: None,
            partition_info: PartitionInfo::default(),
            partition_change: PartitionChange::empty(),
            final_partition_label: None,
            partition_type_partial: Id128::default(),
            partition_type_pending: Id128::default(),
        }
    }
}

impl Default for Transfer {
    fn default() -> Self {
        Self::new()
    }
}
