//! `src/sysupdate/sysupdate-instance.c`: one version of a resource.

use sd_basic::id128::Id128;
use sd_basic::time::{USEC_INFINITY, Usec};

use crate::sysupdate_partition::PartitionInfo;
use crate::sysupdate_resource::{ResourceSide, ResourceType};

/// Derived from the file name or GPT label, or from metadata of the file or partition itself. `u64::MAX` and
/// `USEC_INFINITY` stand for what is not known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstanceMetadata {
    /// Every pattern has one, so it is there after a match.
    pub version: Option<String>,
    pub partition_uuid: Option<Id128>,
    pub partition_flags: Option<u64>,
    pub mtime: Usec,
    pub mode: Option<libc::mode_t>,
    /// Uncompressed.
    pub size: u64,
    /// For boot assessment.
    pub tries_done: u64,
    pub tries_left: u64,
    pub no_auto: Option<bool>,
    pub read_only: Option<bool>,
    pub growfs: Option<bool>,
    /// Of the download, i.e. compressed.
    pub sha256sum: Option<[u8; 32]>,
}

impl Default for InstanceMetadata {
    fn default() -> Self {
        Self {
            version: None,
            partition_uuid: None,
            partition_flags: None,
            mtime: USEC_INFINITY,
            mode: None,
            size: u64::MAX,
            tries_done: u64::MAX,
            tries_left: u64::MAX,
            no_auto: None,
            read_only: None,
            growfs: None,
            sha256sum: None,
        }
    }
}

#[derive(Debug)]
pub struct Instance {
    /// Of the resource this belongs to.
    pub resource_type: ResourceType,
    pub side: ResourceSide,

    pub metadata: InstanceMetadata,

    /// Where we found it, including the prefix `.sysupdate.partial.` or the like.
    pub path: String,
    pub partition_info: PartitionInfo,

    pub is_partial: bool,
    pub is_pending: bool,
}

impl Instance {
    pub fn version(&self) -> &str {
        self.metadata.version.as_deref().unwrap_or_default()
    }
}
