//! `superblocks/superblocks.c`: the list of superblocks, and the values that their probers report.

use bitflags::bitflags;
use sd_basic::Result;

use crate::bytes::{is_empty_id, ltrim, rtrim, unparse_uuid, until_nul};
use crate::encode::{Encoding, to_utf8};
use crate::probe::{Chain, Magic, NO_MAGIC, Probe};

mod adaptec_raid;
mod apfs;
mod bcache;
mod befs;
mod bfs;
mod bitlocker;
mod bluestore;
mod btrfs;
mod cramfs;
mod cs_fvault2;
mod ddf_raid;
mod drbd;
mod drbdmanage;
mod drbdproxy_datalog;
mod erofs;
pub(crate) mod exfat;
mod exfs;
mod ext;
mod f2fs;
mod gfs;
mod hfs;
mod highpoint_raid;
mod hpfs;
mod iso9660;
mod isw_raid;
mod jfs;
mod jmicron_raid;
mod linux_raid;
mod lsi_raid;
mod luks;
mod lvm;
mod minix;
mod mpool;
mod netware;
mod nilfs;
pub(crate) mod ntfs;
mod nvidia_raid;
mod ocfs;
mod promise_raid;
mod refs;
mod reiserfs;
mod romfs;
mod scoutfs;
mod silicon_raid;
mod squashfs;
mod stratis;
mod swap;
mod sysv;
mod ubi;
mod ubifs;
mod udf;
mod ufs;
mod vdo;
pub(crate) mod vfat;
mod via_raid;
mod vmfs;
mod vxfs;
mod xfs;
mod zfs;
mod zonefs;

mod prelude {
    pub(super) use sd_basic::Result;

    pub(super) use super::{Endianness, IdInfo, SuperblockFlags, Usage};
    pub(super) use crate::bytes::{Fields, is_empty_id, swap_guid, unparse_uuid, until_nul};
    pub(super) use crate::encode::Encoding;
    pub(super) use crate::probe::{Magic, Probe};
}

bitflags! {
    /// The values that are wanted. `BLOCK_SIZE`, `UUID_SUB` and some of single file systems are there in any case.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct SuperblockFlags: u32 {
        const LABEL = 1 << 1;
        const LABELRAW = 1 << 2;
        const UUID = 1 << 3;
        const UUIDRAW = 1 << 4;
        const TYPE = 1 << 5;
        /// `SEC_TYPE`, a type of file system that is compatible
        const SECTYPE = 1 << 6;
        const USAGE = 1 << 7;
        const VERSION = 1 << 8;
        /// For [`Probe::do_wipe`]
        const MAGIC = 1 << 9;
        /// Accepts wrong checksums, and reports them as `SBBADCSUM`.
        const BADCSUM = 1 << 10;
        const FSINFO = 1 << 11;
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Usage: u32 {
        const FILESYSTEM = 1 << 1;
        const RAID = 1 << 2;
        const CRYPTO = 1 << 3;
        const OTHER = 1 << 4;
    }
}

impl Default for SuperblockFlags {
    fn default() -> Self {
        Self::LABEL | Self::UUID | Self::TYPE | Self::SECTYPE
    }
}

/// `Ok(false)` if it is something else after all. What was set until then is taken back.
type ProbeFn = fn(&mut Probe<'_>, &'static Magic) -> Result<bool>;

/// `struct blkid_idinfo`
pub(crate) struct IdInfo {
    pub name: &'static str,
    pub usage: Usage,
    /// Shares the device with other file systems on purpose, as on hybrid discs.
    pub tolerant: bool,
    /// Of the device
    pub min_size: u64,
    /// The magic string is enough without one.
    pub probe: Option<ProbeFn>,
    /// The prober looks itself if there are none.
    pub magics: &'static [Magic],
}

impl IdInfo {
    const fn new(
        name: &'static str,
        usage: Usage,
        probe: ProbeFn,
        magics: &'static [Magic],
    ) -> Self {
        Self {
            name,
            usage,
            tolerant: false,
            min_size: 0,
            probe: Some(probe),
            magics,
        }
    }

    const fn magic_only(name: &'static str, usage: Usage, magics: &'static [Magic]) -> Self {
        Self {
            name,
            usage,
            tolerant: false,
            min_size: 0,
            probe: None,
            magics,
        }
    }

    const fn min_size(mut self, min_size: u64) -> Self {
        self.min_size = min_size;
        self
    }

    const fn tolerant(mut self) -> Self {
        self.tolerant = true;
        self
    }
}

pub(crate) const COUNT: usize = IDINFOS.len();

/// In the order in which they are looked for. The first one that is found counts, so this matters.
static IDINFOS: [&IdInfo; 82] = [
    // First, since reading from behind it fails.
    &luks::LUKS_OPAL,
    // RAID
    &linux_raid::LINUX_RAID,
    &ddf_raid::DDF_RAID,
    &isw_raid::ISW_RAID,
    &lsi_raid::LSI_RAID,
    &via_raid::VIA_RAID,
    &silicon_raid::SILICON_RAID,
    &nvidia_raid::NVIDIA_RAID,
    &promise_raid::PROMISE_RAID,
    &highpoint_raid::HIGHPOINT45X,
    &highpoint_raid::HIGHPOINT37X,
    &adaptec_raid::ADAPTEC_RAID,
    &jmicron_raid::JMICRON_RAID,
    &bcache::BCACHE,
    &bcache::BCACHEFS,
    &bluestore::BLUESTORE,
    &drbd::DRBD,
    &drbdmanage::DRBDMANAGE,
    &drbdproxy_datalog::DRBDPROXY_DATALOG,
    &lvm::LVM2,
    &lvm::LVM1,
    &lvm::SNAPSHOT_COW,
    &lvm::VERITY_HASH,
    &lvm::INTEGRITY,
    &luks::LUKS,
    &vmfs::VMFS_VOLUME,
    &ubi::UBI,
    &vdo::VDO,
    &stratis::STRATIS,
    &bitlocker::BITLOCKER,
    &cs_fvault2::CS_FVAULT2,
    // File systems
    &vfat::VFAT,
    &swap::SWSUSPEND,
    &swap::SWAP,
    &xfs::XFS,
    &xfs::XFS_LOG,
    &exfs::EXFS,
    &ext::EXT4DEV,
    &ext::EXT4,
    &ext::EXT3,
    &ext::EXT2,
    &ext::JBD,
    &reiserfs::REISERFS,
    &reiserfs::REISER4,
    &jfs::JFS,
    &udf::UDF,
    &iso9660::ISO9660,
    &zfs::ZFS,
    &hfs::HFSPLUS,
    &hfs::HFS,
    &ufs::UFS,
    &hpfs::HPFS,
    &sysv::SYSV,
    &sysv::XENIX,
    &ntfs::NTFS,
    &refs::REFS,
    &cramfs::CRAMFS,
    &romfs::ROMFS,
    &scoutfs::SCOUTFS_META,
    &scoutfs::SCOUTFS_DATA,
    &minix::MINIX,
    &gfs::GFS,
    &gfs::GFS2,
    &ocfs::OCFS,
    &ocfs::OCFS2,
    &ocfs::ORACLEASM,
    &vxfs::VXFS,
    &squashfs::SQUASHFS,
    &squashfs::SQUASHFS3,
    &netware::NETWARE,
    &btrfs::BTRFS,
    &ubifs::UBIFS,
    &bfs::BFS,
    &vmfs::VMFS,
    &befs::BEFS,
    &nilfs::NILFS2,
    &exfat::EXFAT,
    &f2fs::F2FS,
    &mpool::MPOOL,
    &apfs::APFS,
    &zonefs::ZONEFS,
    &erofs::EROFS,
];

/// Bits for a filter.
pub(crate) fn select(matches: impl Fn(&IdInfo) -> bool) -> u128 {
    let bits = IDINFOS.iter().enumerate();
    bits.filter(|(_, id)| matches(id))
        .fold(0, |bits, (i, _)| bits | 1 << i)
}

/// `blkid_known_fstype()`: whether there is a prober for something of that name, which is not only file systems.
pub fn is_known_filesystem(name: &str) -> bool {
    IDINFOS.iter().any(|id| id.name == name)
}

/// Looks for the next superblock from where the last one was found.
pub(crate) fn probe(pr: &mut Probe<'_>) -> Result<bool> {
    pr.reset_values(Chain::Superblocks);
    if pr.noscan || pr.size == 0 || pr.size <= 1024 && !pr.is_character_device() {
        return Ok(false);
    }
    let state = pr.chain_state(Chain::Superblocks);
    let (first, filter) = (state.idx.map_or(0, |idx| idx + 1), state.filter);
    for (i, id) in IDINFOS.iter().enumerate().skip(first) {
        pr.chain_state(Chain::Superblocks).idx = Some(i);
        // Discs have no room for RAID at the end that could be read, and nobody has it on floppies.
        let unlikely = pr.cdrom && id.usage.intersects(Usage::RAID | Usage::OTHER)
            || pr.tiny && id.usage == Usage::RAID;
        if filter >> i & 1 != 0 || id.min_size > pr.size || unlikely {
            continue;
        }
        if probe_one(pr, id)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn probe_one(pr: &mut Probe<'_>, id: &IdInfo) -> Result<bool> {
    let magic = pr.find_magic(id.magics)?;
    if magic.is_none() && !id.magics.is_empty() {
        return Ok(false);
    }
    if let Some(probe) = id.probe {
        let result = probe(pr, magic.map_or(&NO_MAGIC, |(_, mag)| mag));
        if result != Ok(true) {
            pr.reset_values(Chain::Superblocks);
            return result;
        }
    }
    if pr.superblock_flags.contains(SuperblockFlags::TYPE) {
        pr.set_value("TYPE", id.name);
    }
    if pr.superblock_flags.contains(SuperblockFlags::USAGE) {
        let usage = match id.usage {
            Usage::FILESYSTEM => "filesystem",
            Usage::RAID => "raid",
            Usage::CRYPTO => "crypto",
            _ => "other",
        };
        pr.set_value("USAGE", usage);
    }
    if let Some((offset, mag)) = magic {
        pr.set_magic(offset, mag.magic);
    }
    Ok(true)
}

/// Looks for all of them. The first one counts, but `EUCLEAN` if there are others which cannot be there at the same time. What is
/// behind RAID or encryption is not of interest, and on something as small as a floppy other finds are leftovers.
pub(crate) fn safeprobe(pr: &mut Probe<'_>) -> Result<bool> {
    let mut first = None;
    let (mut count, mut intolerant) = (0, false);
    let mut last_usage = Usage::empty();
    while probe(pr)? {
        if pr.tiny && count == 0 {
            return Ok(true);
        }
        count += 1;
        let Some(idx) = pr.chain_state(Chain::Superblocks).idx else {
            break;
        };
        last_usage = IDINFOS[idx].usage;
        if last_usage.intersects(Usage::RAID | Usage::CRYPTO) {
            break;
        }
        intolerant |= !IDINFOS[idx].tolerant;
        if first.is_none() {
            first = Some((pr.save_values(Chain::Superblocks), last_usage));
        }
    }
    if count > 1 && intolerant {
        return Err(sd_basic::Errno::EUCLEAN);
    }
    if let Some((values, usage)) = first {
        pr.reset_values(Chain::Superblocks);
        pr.restore_values(values);
        last_usage = usage;
    }
    // The partition table of a RAID1 can be seen on its members, but it is not theirs.
    if last_usage == Usage::RAID {
        pr.ignore_partitions = true;
    }
    Ok(count > 0)
}

pub(crate) enum Endianness {
    Little,
    Big,
}

/// How probers report what they found, as far as somebody wants to know.
impl Probe<'_> {
    pub(crate) fn wants(&self, flag: SuperblockFlags) -> bool {
        self.superblock_flags.contains(flag)
    }

    fn set_version(&mut self, version: impl Into<Vec<u8>>) {
        if self.wants(SuperblockFlags::VERSION) {
            self.set_value("VERSION", version);
        }
    }

    fn set_block_size(&mut self, size: u32) {
        self.set_value("BLOCK_SIZE", size.to_string());
    }

    fn set_fsinfo(&mut self, name: &'static str, value: u64) {
        if self.wants(SuperblockFlags::FSINFO) {
            self.set_value(name, value.to_string());
        }
    }

    /// What the file system can use for data
    fn set_fssize(&mut self, size: u64) {
        self.set_fsinfo("FSSIZE", size);
    }

    fn set_fslastblock(&mut self, block: u64) {
        self.set_fsinfo("FSLASTBLOCK", block);
    }

    fn set_fsblocksize(&mut self, size: u32) {
        self.set_fsinfo("FSBLOCKSIZE", size.into());
    }

    fn set_fsendianness(&mut self, endianness: &Endianness) {
        if self.wants(SuperblockFlags::FSINFO) {
            let value = match endianness {
                Endianness::Little => "LITTLE",
                Endianness::Big => "BIG",
            };
            self.set_value("ENDIANNESS", value);
        }
    }

    fn set_text(&mut self, name: &'static str, text: &[u8]) {
        if !text.is_empty() {
            self.set_value(name, text);
        }
    }

    /// An ID that is text and counts as a label.
    fn set_id_label(&mut self, name: &'static str, data: &[u8]) {
        if self.wants(SuperblockFlags::LABEL) {
            self.set_text(name, ltrim(rtrim(until_nul(data))));
        }
    }

    fn set_utf8_id_label(&mut self, name: &'static str, data: &[u8], encoding: Encoding) {
        let text = to_utf8(encoding, data, data.len() * 3 + 1);
        self.set_id_label(name, &text);
    }

    fn set_label(&mut self, label: &[u8]) {
        if self.wants(SuperblockFlags::LABELRAW) {
            self.set_value("LABEL_RAW", label);
        }
        if self.wants(SuperblockFlags::LABEL) {
            self.set_text("LABEL", rtrim(until_nul(label)));
        }
    }

    /// For formats where an empty one is none, not even a raw one.
    fn set_label_if_any(&mut self, label: &[u8]) {
        if label[0] != 0 {
            self.set_label(label);
        }
    }

    fn set_utf8_label(&mut self, label: &[u8], encoding: Encoding) {
        if self.wants(SuperblockFlags::LABELRAW) {
            self.set_value("LABEL_RAW", label);
        }
        if self.wants(SuperblockFlags::LABEL) {
            let text = to_utf8(encoding, label, label.len() * 3 + 1);
            self.set_text("LABEL", rtrim(&text));
        }
    }

    /// `text` is what `id` looks like. An ID of zeros is none.
    fn set_formatted_uuid(&mut self, id: &[u8], text: impl Into<Vec<u8>>) {
        if is_empty_id(id) {
            return;
        }
        if self.wants(SuperblockFlags::UUIDRAW) {
            self.set_value("UUID_RAW", id);
        }
        if self.wants(SuperblockFlags::UUID) {
            self.set_text("UUID", &text.into());
        }
    }

    fn set_uuid(&mut self, id: &[u8; 16]) {
        self.set_formatted_uuid(id, unparse_uuid(id));
    }

    fn set_uuid_as(&mut self, name: &'static str, id: &[u8; 16]) {
        if !is_empty_id(id) {
            self.set_value(name, unparse_uuid(id));
        }
    }

    /// An ID that the superblock has as text. Returns whether there is one.
    fn set_text_uuid(&mut self, id: &[u8]) -> bool {
        if id.first().is_none_or(|b| *b == 0) {
            return false;
        }
        if self.wants(SuperblockFlags::UUIDRAW) {
            self.set_value("UUID_RAW", id);
        }
        if self.wants(SuperblockFlags::UUID) {
            self.set_text("UUID", rtrim(until_nul(id)));
        }
        true
    }
}
