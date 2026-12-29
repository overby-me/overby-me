//! The types of repart.c and their string tables.

use crate::arguments::arg;
use indexmap::IndexMap;
use sd_basic::architecture::Architecture;
use sd_basic::btrfs_util::BtrfsSubvolFlags;
use sd_basic::copy::CopyFlags;
use sd_basic::gpt::GptPartitionType;
use sd_basic::id128::Id128;
use sd_basic::memory_util::Erased;
use sd_basic::sha256::SHA256_DIGEST_SIZE;
use sd_basic::string_table;
use sd_basic::time::{RateLimit, USEC_PER_MSEC};
use sd_basic::{Errno, Result};
use sd_fdisk::{FdiskContext, FdiskPartition};
use sd_shared::crypto_util::{PrivateKey, X509};
use sd_tpm2::tpm2_util::Tpm2PCRValue;
use std::cell::Cell;
use std::os::fd::OwnedFd;

pub const U64_KB: u64 = 1024;
pub const U64_MB: u64 = 1024 * U64_KB;

/// If not configured otherwise use a minimal partition size of 10M.
pub const DEFAULT_MIN_SIZE: u64 = 10 * U64_MB;
/// Hard lower limit for new partition sizes.
pub const HARD_MIN_SIZE: u64 = 4096;
/// We know up front we're never going to put more than this in a verity sig partition.
pub const VERITY_SIG_SIZE: u64 = HARD_MIN_SIZE * 4;
/// LUKS2 takes off 16M of the partition size with its metadata by default.
pub const LUKS2_METADATA_SIZE: u64 = 16 * U64_MB;
/// To do LUKS2 offline encryption, some extra free space is needed at the end of the partition.
pub const LUKS2_METADATA_KEEP_FREE: u64 = LUKS2_METADATA_SIZE * 2;
/// The LUKS2 binary header reserves 48 bytes for the label, including the trailing NUL byte.
pub const LUKS2_LABEL_MAX: usize = 47;
/// LUKS2 default volume key size (no integrity).
pub const VOLUME_KEY_SIZE: usize = 512 / 8;
/// If the partitions are aligned to 4K, file systems of this sector size are compatible with
/// devices that have sectors of 512, 1024 and 2048 bytes as well.
pub const DEFAULT_FILESYSTEM_SECTOR_SIZE: u64 = 4096;
/// See "Configure UEFI/GPT-based hard drive partitions" in Microsoft's documentation.
pub const ESP_MIN_SIZE: u64 = 100 * U64_MB;
pub const ESP_MIN_SIZE_4K: u64 = 260 * U64_MB;

/// In UTF-16 code units.
pub const GPT_LABEL_MAX: usize = 36;

pub const APIVFS_TMP_DIRS: [&str; 6] = ["proc", "sys", "dev", "tmp", "run", "var/tmp"];

pub const AUTOMATIC_FSTAB_HEADER_START: &str =
    "# Start section ↓ of automatically generated fstab by systemd-repart";
pub const AUTOMATIC_FSTAB_HEADER_END: &str =
    "# End section ↑ of automatically generated fstab by systemd-repart";

string_table! {
    pub enum EmptyMode {
        /// No choice has been made yet.
        Unset = "unset",
        /// Refuse empty disks, never create a partition table.
        Refuse = "refuse",
        /// Allow empty disks, create a partition table if necessary.
        Allow = "allow",
        /// Require an empty disk, create a partition table.
        Require = "require",
        /// Make the disk empty, erase everything, create a partition table always.
        Force = "force",
        /// Create the disk as a file, create a partition table always.
        Create = "create",
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FilterPartitionsType {
    #[default]
    None,
    Exclude,
    Include,
}

string_table! {
    pub enum AppendMode { No = "no", Auto = "auto", Replace = "replace" }
}

string_table! {
    pub enum ProgressPhase {
        LoadingDefinitions = "loading-definitions",
        LoadingTable = "loading-table",
        OpeningCopyBlockSources = "opening-copy-block-sources",
        OpeningBlockDeviceReplaceSources = "opening-block-device-replace-sources",
        AcquiringPartitionLabels = "acquiring-partition-labels",
        Minimizing = "minimizing",
        Placing = "placing",
        WipingDisk = "wiping-disk",
        WipingPartition = "wiping-partition",
        CopyingPartition = "copying-partition",
        FormattingPartition = "formatting-partition",
        AdjustingPartition = "adjusting-partition",
        WritingTable = "writing-table",
        RereadingTable = "rereading-table",
        ReplacingDevice = "replacing-device",
    }
}

string_table! {
    pub enum EncryptMode {
        Off = "off",
        KeyFile = "key-file",
        Tpm2 = "tpm2",
        KeyFileTpm2 = "key-file+tpm2",
    }
}

string_table! {
    pub enum IntegrityMode {
        Off = "off",
        /// LUKS2 storage when encrypted.
        Inline = "inline",
    }
}

string_table! {
    pub enum IntegrityAlg {
        HmacSha1 = "hmac-sha1",
        HmacSha256 = "hmac-sha256",
        HmacSha512 = "hmac-sha512",
    }
}

string_table! {
    pub enum EncryptKDF { Argon2id = "argon2id", Pbkdf2 = "pbkdf2", Minimal = "minimal" }
}

string_table! {
    pub enum VerityMode { Off = "off", Data = "data", Hash = "hash", Sig = "signature" }
}

string_table! {
    pub enum MinimizeMode { Off = "off", Best = "best", Guess = "guess" }
}

#[derive(Clone, Debug)]
pub struct PartitionMountPoint {
    pub where_: String,
    pub options: Option<String>,
}

#[derive(Clone, Debug)]
pub struct PartitionEncryptedVolume {
    pub name: Option<String>,
    pub keyfile: Option<String>,
    pub options: Option<String>,
    pub fixate_volume_key: bool,
}

#[derive(Clone, Debug)]
pub struct CopyFiles {
    pub source: String,
    pub target: String,
    pub flags: CopyFlags,
}

/// A file system that is created on a new partition while its contents come from an existing
/// device: `btrfs replace` moves them over.
pub struct BtrfsReplacement {
    pub devid: u64,
    pub mountpoint_fd: OwnedFd,
    /// Just kept open, or the device might be collected.
    pub _source_fd: OwnedFd,
    pub source_path: String,
    pub source_size: u64,
    pub done: bool,
}

/// Index into [`Context::partitions`]. Valid as long as the context, also after the partition was
/// taken out of [`Context::order`].
pub type PartitionId = usize;
/// Index into [`Context::areas`].
pub type FreeAreaId = usize;

/// `u64::MAX` means "not set" for all sizes, offsets and the partition number.
pub struct Partition {
    pub definition_path: Option<String>,
    pub drop_in_files: Vec<String>,

    pub type_: GptPartitionType,
    pub current_uuid: Id128,
    pub new_uuid: Id128,
    pub new_uuid_is_set: bool,
    /// Used for the GPT partition label and the label in the file system's superblock.
    pub current_label: Option<String>,
    pub new_label: Option<String>,
    /// Used for the LUKS superblock.
    pub new_volume_label: Option<String>,

    pub fs_uuid: Id128,
    pub luks_uuid: Id128,
    pub verity_uuid: Id128,
    pub verity_salt: [u8; SHA256_DIGEST_SIZE],

    pub dropped: bool,
    pub factory_reset: bool,
    pub discarded: bool,
    pub priority: i32,

    pub weight: u32,
    pub padding_weight: u32,

    pub current_size: u64,
    pub new_size: u64,
    pub size_min: u64,
    pub size_max: u64,

    pub current_padding: u64,
    pub new_padding: u64,
    pub padding_min: u64,
    pub padding_max: u64,

    pub partno: u64,
    pub offset: u64,

    pub current_partition: Option<FdiskPartition>,
    pub padding_area: Option<FreeAreaId>,
    pub allocated_to_area: Option<FreeAreaId>,

    pub copy_blocks_path: Option<String>,
    pub copy_blocks_path_is_our_file: bool,
    pub copy_blocks_auto: bool,
    pub copy_blocks_root: Option<String>,
    pub copy_blocks_fd: Option<OwnedFd>,
    pub copy_blocks_offset: u64,
    pub copy_blocks_size: u64,
    pub copy_blocks_done: u64,

    pub format: Option<String>,
    pub block_device_replace: Option<String>,
    pub btrfs_replaced: Option<BtrfsReplacement>,
    pub volume_name: Option<String>,
    pub exclude_files_source: Vec<String>,
    pub exclude_files_target: Vec<String>,
    pub make_directories: Vec<String>,
    /// Pairs of a path and what it points to.
    pub make_symlinks: Vec<(String, String)>,
    pub subvolumes: IndexMap<String, BtrfsSubvolFlags>,
    pub default_subvolume: Option<String>,
    pub encrypt: EncryptMode,
    pub key: Erased,
    pub tpm2_hash_pcr_values: Vec<Tpm2PCRValue>,
    pub integrity: IntegrityMode,
    pub integrity_alg: IntegrityAlg,
    pub encrypt_kdf: Option<EncryptKDF>,
    pub verity: VerityMode,
    pub verity_match_key: Option<String>,
    pub minimize: MinimizeMode,
    pub verity_data_block_size: u64,
    pub verity_hash_block_size: u64,
    pub compression: Option<String>,
    pub compression_level: Option<String>,
    pub fs_sector_size: u64,

    pub discard: Option<bool>,
    pub add_validatefs: Option<bool>,
    pub copy_files: Vec<CopyFiles>,

    pub gpt_flags: u64,
    pub no_auto: Option<bool>,
    pub read_only: Option<bool>,
    pub growfs: Option<bool>,

    pub roothash: Vec<u8>,

    pub split_name_format: Option<String>,
    pub split_path: Option<String>,
    /// Whether that file is ours, to be removed if something fails. Upstream removes it in any case, and with it
    /// what was there before.
    pub split_path_is_our_file: Cell<bool>,

    pub mountpoints: Vec<PartitionMountPoint>,
    pub encrypted_volume: Option<PartitionEncryptedVolume>,

    pub last_percent: Option<u32>,
    pub progress_ratelimit: RateLimit,

    pub supplement_for_name: Option<String>,
    pub supplement_for: Option<PartitionId>,
    pub supplemented_by: Option<PartitionId>,
    pub suppressing_supplement: bool,

    pub siblings: [Option<PartitionId>; VerityMode::COUNT],
}

impl Partition {
    /// `partition_new()`
    pub fn new() -> Self {
        Self {
            definition_path: None,
            drop_in_files: Vec::new(),
            type_: GptPartitionType {
                uuid: Id128::NULL,
                name: None,
                arch: None,
                designator: None,
            },
            current_uuid: Id128::NULL,
            new_uuid: Id128::NULL,
            new_uuid_is_set: false,
            current_label: None,
            new_label: None,
            new_volume_label: None,
            fs_uuid: Id128::NULL,
            luks_uuid: Id128::NULL,
            verity_uuid: Id128::NULL,
            verity_salt: [0; SHA256_DIGEST_SIZE],
            dropped: false,
            factory_reset: false,
            discarded: false,
            priority: 0,
            weight: 1000,
            padding_weight: 0,
            current_size: u64::MAX,
            new_size: u64::MAX,
            size_min: u64::MAX,
            size_max: u64::MAX,
            current_padding: u64::MAX,
            new_padding: u64::MAX,
            padding_min: u64::MAX,
            padding_max: u64::MAX,
            partno: u64::MAX,
            offset: u64::MAX,
            current_partition: None,
            padding_area: None,
            allocated_to_area: None,
            copy_blocks_path: None,
            copy_blocks_path_is_our_file: false,
            copy_blocks_auto: false,
            copy_blocks_root: None,
            copy_blocks_fd: None,
            copy_blocks_offset: u64::MAX,
            copy_blocks_size: u64::MAX,
            copy_blocks_done: 0,
            format: None,
            block_device_replace: None,
            btrfs_replaced: None,
            volume_name: None,
            exclude_files_source: Vec::new(),
            exclude_files_target: Vec::new(),
            make_directories: Vec::new(),
            make_symlinks: Vec::new(),
            subvolumes: IndexMap::new(),
            default_subvolume: None,
            encrypt: EncryptMode::Off,
            key: Erased::default(),
            tpm2_hash_pcr_values: Vec::new(),
            integrity: IntegrityMode::Off,
            integrity_alg: IntegrityAlg::HmacSha1,
            encrypt_kdf: None,
            verity: VerityMode::Off,
            verity_match_key: None,
            minimize: MinimizeMode::Off,
            verity_data_block_size: u64::MAX,
            verity_hash_block_size: u64::MAX,
            compression: None,
            compression_level: None,
            fs_sector_size: u64::MAX,
            discard: None,
            add_validatefs: None,
            copy_files: Vec::new(),
            gpt_flags: 0,
            no_auto: None,
            read_only: None,
            growfs: None,
            roothash: Vec::new(),
            split_name_format: None,
            split_path: None,
            split_path_is_our_file: Cell::new(false),
            mountpoints: Vec::new(),
            encrypted_volume: None,
            last_percent: None,
            progress_ratelimit: RateLimit::new(100 * USEC_PER_MSEC, 1),
            supplement_for_name: None,
            supplement_for: None,
            supplemented_by: None,
            suppressing_supplement: false,
            siblings: [None; VerityMode::COUNT],
        }
    }

    /// Another partition of the same verity set. `ENXIO` if there is none, which only the signature may
    /// be missing for.
    pub fn sibling(&self, mode: VerityMode) -> Result<PartitionId> {
        self.siblings[mode as usize].ok_or(Errno::ENXIO)
    }

    /// `PARTITION_IS_FOREIGN()`
    pub fn is_foreign(&self) -> bool {
        self.definition_path.is_none()
    }

    /// `PARTITION_EXISTS()`
    pub fn exists(&self) -> bool {
        self.current_partition.is_some()
    }

    pub fn definition(&self) -> &str {
        self.definition_path.as_deref().unwrap_or("n/a")
    }

    pub fn format(&self) -> &str {
        self.format.as_deref().unwrap_or("n/a")
    }
}

impl Drop for Partition {
    fn drop(&mut self) {
        if self.copy_blocks_path_is_our_file {
            unlink_and_free(&mut self.copy_blocks_path);
        }
        if self.split_path_is_our_file.get() {
            unlink_and_free(&mut self.split_path);
        }
    }
}

fn unlink_and_free(path: &mut Option<String>) {
    if let Some(p) = path.take() {
        let _ = std::fs::remove_file(p);
    }
}

#[derive(Clone, Copy, Debug)]
pub struct FreeArea {
    pub after: Option<PartitionId>,
    pub size: u64,
    pub allocated: u64,
}

pub struct Context {
    pub definitions: Vec<String>,

    /// Storage for the partitions. What upstream has in its list is in `order`.
    pub partitions: Vec<Partition>,
    pub order: Vec<PartitionId>,

    /// Storage for the areas, `free_areas` has them in the current order.
    pub areas: Vec<FreeArea>,
    pub free_areas: Vec<FreeAreaId>,

    pub start: u64,
    pub end: u64,
    pub total: u64,

    pub fdisk_context: Option<FdiskContext>,
    pub sector_size: u64,
    pub grain_size: u64,
    pub default_fs_sector_size: u64,

    pub seed: Id128,

    pub node: Option<String>,
    pub node_is_our_file: bool,
    pub backing_fd: Option<OwnedFd>,

    pub empty: EmptyMode,
    pub dry_run: bool,

    pub from_scratch: bool,

    pub certificate: Option<X509>,
    pub private_key: Option<PrivateKey>,

    pub defer_partitions_empty: bool,
    pub defer_partitions_factory_reset: bool,

    /// If "more" is used on the Varlink call, progress information goes over this link.
    pub link: Option<crate::varlink::Link>,

    pub needs_rescan: bool,

    /// `--tpm2-public-key-pcrs=`, until it turns out that there is no key.
    pub tpm2_public_key_pcr_mask: Cell<u32>,
}

impl Context {
    /// `context_new()`
    pub fn new(definitions: &[String], empty: EmptyMode, dry_run: bool, seed: Id128) -> Self {
        Self {
            definitions: definitions.to_vec(),
            partitions: Vec::new(),
            order: Vec::new(),
            areas: Vec::new(),
            free_areas: Vec::new(),
            start: u64::MAX,
            end: u64::MAX,
            total: u64::MAX,
            fdisk_context: None,
            sector_size: 0,
            grain_size: 0,
            default_fs_sector_size: 0,
            seed,
            node: None,
            node_is_our_file: false,
            backing_fd: None,
            empty,
            dry_run,
            from_scratch: false,
            certificate: None,
            private_key: None,
            defer_partitions_empty: false,
            defer_partitions_factory_reset: false,
            link: None,
            needs_rescan: false,
            tpm2_public_key_pcr_mask: Cell::new(arg().tpm2_public_key_pcr_mask),
        }
    }

    /// The partitions in order. A copy, so that the loop's body can change the context.
    pub fn ids(&self) -> Vec<PartitionId> {
        self.order.clone()
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &Partition> {
        self.order.iter().map(|&i| &self.partitions[i])
    }

    /// `LIST_APPEND()` of a new partition.
    pub fn append(&mut self, p: Partition) -> PartitionId {
        let id = self.partitions.len();
        self.partitions.push(p);
        self.order.push(id);
        id
    }

    /// A new partition at some place of the order.
    pub fn insert(&mut self, position: usize, p: Partition) -> PartitionId {
        let id = self.partitions.len();
        self.partitions.push(p);
        self.order.insert(position, id);
        id
    }

    /// `PARTITION_SUPPRESSED()`
    pub fn suppressed(&self, id: PartitionId) -> bool {
        self.partitions[id]
            .supplement_for
            .is_some_and(|f| self.partitions[f].suppressing_supplement)
    }

    /// The supplement whose settings are merged into those of the partition.
    pub fn supplement_of<'a>(&'a self, p: &Partition) -> Option<&'a Partition> {
        p.supplemented_by
            .filter(|_| p.suppressing_supplement)
            .map(|s| &self.partitions[s])
    }

    /// `partition_unlink_supplement()`
    pub fn partition_unlink_supplement(&mut self, id: PartitionId) {
        let p = &mut self.partitions[id];
        assert!(
            p.supplement_for.is_none() || p.supplemented_by.is_none(),
            "a supplement cannot have one itself"
        );
        let (supplemented_by, supplement_for) = (p.supplemented_by.take(), p.supplement_for.take());
        p.supplement_for_name = None;
        p.suppressing_supplement = false;
        if let Some(by) = supplemented_by {
            self.partitions[by].supplement_for = None;
        }
        if let Some(target) = supplement_for {
            self.partitions[target].supplemented_by = None;
            self.partitions[target].suppressing_supplement = false;
        }
    }

    /// `partition_unlink_and_free()`
    pub fn partition_unlink_and_free(&mut self, id: PartitionId) {
        self.order.retain(|&i| i != id);
        self.partition_unlink_supplement(id);
        self.partitions[id] = Partition::new();
    }

    /// `partition_foreignize()`: resets several parameters set through the definition file to make
    /// the partition foreign.
    pub fn partition_foreignize(&mut self, id: PartitionId) {
        let p = &mut self.partitions[id];

        p.definition_path = None;
        p.drop_in_files.clear();
        p.copy_blocks_path = None;
        p.copy_blocks_fd = None;
        p.copy_blocks_root = None;
        p.format = None;
        p.block_device_replace = None;
        p.btrfs_replaced = None;
        p.volume_name = None;
        p.exclude_files_source.clear();
        p.exclude_files_target.clear();
        p.make_directories.clear();
        p.make_symlinks.clear();
        p.subvolumes.clear();
        p.default_subvolume = None;
        p.tpm2_hash_pcr_values.clear();
        p.verity_match_key = None;
        p.compression = None;
        p.compression_level = None;
        p.key = Erased::default();
        p.copy_files.clear();

        p.priority = 0;
        p.weight = 1000;
        p.padding_weight = 0;
        p.size_min = u64::MAX;
        p.size_max = u64::MAX;
        p.padding_min = u64::MAX;
        p.padding_max = u64::MAX;
        p.no_auto = None;
        p.read_only = None;
        p.growfs = None;
        p.verity = VerityMode::Off;
        p.add_validatefs = Some(false);
        p.fs_sector_size = u64::MAX;
        p.discard = None;

        p.mountpoints.clear();
        p.encrypted_volume = None;

        self.partition_unlink_supplement(id);
    }

    /// `context_disarm_auto_removal()`: keeps the artifacts, which are complete now.
    pub fn disarm_auto_removal(&mut self) {
        self.node = None;
        for id in self.ids() {
            self.partitions[id].split_path = None;
        }
    }

    #[expect(
        clippy::expect_used,
        reason = "only used between loading and unloading the partition table"
    )]
    pub fn fdisk(&self) -> &FdiskContext {
        self.fdisk_context.as_ref().expect("partition table loaded")
    }

    #[expect(
        clippy::expect_used,
        reason = "only used between loading and unloading the partition table"
    )]
    pub fn fdisk_mut(&mut self) -> &mut FdiskContext {
        self.fdisk_context.as_mut().expect("partition table loaded")
    }

    pub fn node(&self) -> &str {
        self.node.as_deref().unwrap_or("n/a")
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        if self.node_is_our_file {
            unlink_and_free(&mut self.node);
        }
    }
}

pub fn determine_grain_size(sector_size: u64) -> u64 {
    let grain = arg().grain_size;
    (if grain > 0 { grain } else { 4096 }).max(sector_size)
}

pub fn round_down_size(v: u64, p: u64) -> u64 {
    (v / p) * p
}

/// `u64::MAX` on overflow.
pub fn round_up_size(v: u64, p: u64) -> u64 {
    v.div_ceil(p).saturating_mul(p)
}

pub fn partition_type_exclude(type_: &GptPartitionType) -> bool {
    let filter = arg().filter_partitions_type;
    if filter == FilterPartitionsType::None {
        return false;
    }
    let listed = arg().filter_partitions.iter().any(|t| t.uuid == type_.uuid);
    listed == (filter == FilterPartitionsType::Exclude)
}

pub fn partition_type_defer(type_: &GptPartitionType) -> bool {
    arg().defer_partitions.iter().any(|t| t.uuid == type_.uuid)
}

pub fn architecture() -> Option<Architecture> {
    arg().architecture
}
