//! What is on a block device or in an image file: file systems and partition tables. This stands in for
//! libblkid, in the "safe" mode in which upstream uses it: all that is known is looked for, and if there is
//! more than one thing the result is `EUCLEAN`.
//!
//! Known are the file systems that dissection may mount, a few more that are common, LUKS and dm-verity, and as
//! partition tables GPT and MBR. The checks, down to their order, are those of libblkid 2.42.

use std::os::fd::{AsRawFd, BorrowedFd};

use nix::sys::stat::fstat;
use nix::sys::uio::pread;
use sd_basic::id128::{Id128, sd_id128_from_string};
use sd_basic::sha256::sha256_direct;
use sd_basic::{Errno, Result};

use crate::blockdev_util::{blockdev_get_device_size, blockdev_get_sector_size};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Usage {
    Filesystem,
    Crypto,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Superblock {
    /// As in mount(8) for file systems, otherwise "swap", "crypto_LUKS" or "DM_verity_hash".
    pub kind: &'static str,
    pub usage: Usage,
    /// `None` also if it is not one that has 128 bits, as with FAT.
    pub uuid: Option<Id128>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartitionType {
    Gpt(Id128),
    Mbr(u8),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Partition {
    pub partno: u32,
    /// In units of 512 bytes, like the size.
    pub start: u64,
    pub size: u64,
    pub kind: PartitionType,
    /// The attributes in a GPT, the boot indicator in an MBR.
    pub flags: u64,
    pub uuid: Option<Id128>,
    pub name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartitionTable {
    /// "gpt", "dos", or "PMBR" for a protective MBR without a valid GPT.
    pub kind: &'static str,
    pub uuid: Option<Id128>,
    pub partitions: Vec<Partition>,
}

pub struct Probe<'a> {
    fd: BorrowedFd<'a>,
    offset: u64,
    size: u64,
    sector_size: u32,
    tiny: bool,
}

/// Like a floppy.
const TINY_MAX: u64 = 1440 * 1024;
/// Nothing is looked for in so little.
const TOO_SMALL: u64 = 1024;

impl<'a> Probe<'a> {
    /// Looks at the part from `offset` on, all of it if `size` is 0. `EINVAL` if that is more than there is. An offset
    /// behind the end is no error, there is just nothing.
    pub fn new(fd: BorrowedFd<'a>, offset: u64, size: u64) -> Result<Self> {
        let st = fstat(fd)?;
        let kind = st.st_mode & libc::S_IFMT;
        let total = match kind {
            libc::S_IFBLK => blockdev_get_device_size(fd)?,
            libc::S_IFREG | libc::S_IFCHR => st.st_size as u64,
            _ => return Err(Errno::EINVAL),
        };
        if size != 0 && offset.checked_add(size).is_none_or(|end| end > total) {
            return Err(Errno::EINVAL);
        }
        let size = if size == 0 {
            total.saturating_sub(offset)
        } else {
            size
        };
        let sector_size = if kind == libc::S_IFBLK {
            blockdev_get_sector_size(fd).unwrap_or(512)
        } else {
            512
        };
        Ok(Self {
            fd,
            offset,
            size,
            sector_size,
            tiny: size <= TINY_MAX && kind != libc::S_IFCHR,
        })
    }

    pub fn set_sector_size(&mut self, sector_size: u32) {
        self.sector_size = sector_size;
    }

    /// `None` if that is outside of the device.
    fn read(&self, offset: u64, len: usize) -> Result<Option<Vec<u8>>> {
        if offset
            .checked_add(len as u64)
            .is_none_or(|end| end > self.size)
        {
            return Ok(None);
        }
        let mut buf = vec![0; len];
        let mut done = 0;
        while done < len {
            let at = (self.offset + offset + done as u64) as libc::off_t;
            match pread(self.fd, &mut buf[done..], at) {
                Ok(0) => return Ok(None),
                Ok(n) => done += n,
                Err(Errno::EINTR) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(Some(buf))
    }

    /// Whether these bytes are at this place.
    fn has_magic(&self, offset: u64, magic: &[u8]) -> Result<bool> {
        Ok(self.read(offset, magic.len())?.is_some_and(|b| b == magic))
    }

    /// `do_safeprobe()` for superblocks. If there is a list of `types` all others are not even looked for.
    pub fn superblock(&self, types: Option<&[&str]>) -> Result<Option<Superblock>> {
        if self.size <= TOO_SMALL {
            return Ok(None);
        }
        let mut first = None;
        let (mut count, mut intolerant) = (0, false);
        for (kind, min_size, probe) in SUPERBLOCKS {
            if types.is_some_and(|t| !t.contains(kind)) || self.size < *min_size {
                continue;
            }
            let Some(sb) = probe(self)? else { continue };
            // Of a floppy the first result is good enough. Encryption is what counts if there is any, what else is
            // found may be a leftover.
            if self.tiny && count == 0 {
                return Ok(Some(sb));
            }
            count += 1;
            first.get_or_insert(sb);
            if sb.usage == Usage::Crypto {
                break;
            }
            // Hybrid images have an ISO 9660 file system next to something else on purpose.
            intolerant |= sb.kind != "iso9660";
        }
        if count > 1 && intolerant {
            Err(Errno::EUCLEAN)
        } else {
            Ok(first)
        }
    }

    pub fn partition_table(&self) -> Result<Option<PartitionTable>> {
        if self.size <= TOO_SMALL {
            return Ok(None);
        }
        let Some(mbr) = self.read(0, 512)? else {
            return Ok(None);
        };
        if mbr[510..512] != [0x55, 0xaa] {
            return Ok(None);
        }
        if let Some(t) = self.probe_dos(&mbr)? {
            return Ok(Some(t));
        }
        if !mbr_partitions(&mbr).any(|p| p.kind == MBR_GPT_PARTITION) {
            return Ok(None);
        }
        let pmbr = PartitionTable {
            kind: "PMBR",
            uuid: None,
            partitions: Vec::new(),
        };
        Ok(Some(self.probe_gpt()?.unwrap_or(pmbr)))
    }
}

type ProbeFn = fn(&Probe) -> Result<Option<Superblock>>;

/// In libblkid's order: the first one found is reported where that matters.
static SUPERBLOCKS: &[(&str, u64, ProbeFn)] = &[
    ("DM_verity_hash", 0, probe_verity_hash),
    ("crypto_LUKS", 0, probe_luks),
    ("vfat", 0, probe_vfat),
    ("swap", 10 * 4096, probe_swap),
    ("xfs", 0, probe_xfs),
    ("ext4", 0, |p| probe_ext(p, "ext4")),
    ("ext3", 0, |p| probe_ext(p, "ext3")),
    ("ext2", 0, |p| probe_ext(p, "ext2")),
    ("iso9660", 0, probe_iso9660),
    ("squashfs", 0, probe_squashfs),
    ("btrfs", 1024 * 1024, probe_btrfs),
    ("exfat", 0, probe_exfat),
    ("f2fs", 0, probe_f2fs),
    ("erofs", 0, probe_erofs),
];

/// A field of a structure, which has to be within the slice.
pub(crate) fn bytes_at<const N: usize>(b: &[u8], at: usize) -> [u8; N] {
    let mut field = [0; N];
    field.copy_from_slice(&b[at..at + N]);
    field
}

fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(bytes_at(b, at))
}

pub(crate) fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes_at(b, at))
}

pub(crate) fn le64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes_at(b, at))
}

fn be16(b: &[u8], at: usize) -> u16 {
    le16(b, at).swap_bytes()
}

fn be32(b: &[u8], at: usize) -> u32 {
    le32(b, at).swap_bytes()
}

fn be64(b: &[u8], at: usize) -> u64 {
    le64(b, at).swap_bytes()
}

fn id_at(b: &[u8], at: usize) -> Id128 {
    Id128::from_bytes(bytes_at(b, at))
}

/// A GUID has its first three fields in little endian.
pub(crate) fn guid_at(b: &[u8], at: usize) -> Id128 {
    let mut id: [u8; 16] = bytes_at(b, at);
    id[0..4].reverse();
    id[4..6].reverse();
    id[6..8].reverse();
    Id128::from_bytes(id)
}

fn found(kind: &'static str, uuid: Id128) -> Result<Option<Superblock>> {
    Ok(Some(Superblock {
        kind,
        usage: Usage::Filesystem,
        uuid: (!uuid.is_null()).then_some(uuid),
    }))
}

const fn crc_table(polynomial: u32) -> [u32; 256] {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                c >> 1 ^ polynomial
            } else {
                c >> 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

static CRC32: [u32; 256] = crc_table(0xedb8_8320);
static CRC32C: [u32; 256] = crc_table(0x82f6_3b78);

/// Without the final inversion, which not all formats have.
fn crc(table: &[u32; 256], seed: u32, data: &[u8]) -> u32 {
    data.iter().fold(seed, |c, b| {
        c >> 8 ^ table[((c ^ u32::from(*b)) & 0xff) as usize]
    })
}

/// The field with the checksum itself counts as zero.
fn crc_excluding(table: &[u32; 256], data: &[u8], at: usize) -> u32 {
    let c = crc(table, !0, &data[..at]);
    crc(table, crc(table, c, &[0; 4]), &data[at + 4..])
}

fn probe_verity_hash(p: &Probe) -> Result<Option<Superblock>> {
    let Some(sb) = p.read(0, 32)? else {
        return Ok(None);
    };
    if &sb[..8] != b"verity\0\0" || le32(&sb, 8) != 1 {
        return Ok(None);
    }
    Ok(Some(Superblock {
        kind: "DM_verity_hash",
        usage: Usage::Crypto,
        uuid: Some(id_at(&sb, 16)),
    }))
}

fn probe_luks(p: &Probe) -> Result<Option<Superblock>> {
    let Some(h) = p.read(0, 512)? else {
        return Ok(None);
    };
    if &h[..6] != b"LUKS\xba\xbe" || be16(&h, 6) == 2 && be64(&h, 256) != 0 {
        return Ok(None);
    }
    let uuid = h[168..208]
        .split(|b| *b == 0)
        .next()
        .and_then(|u| str::from_utf8(u).ok());
    let uuid = uuid.and_then(|u| sd_id128_from_string(u).ok());
    Ok(Some(Superblock {
        kind: "crypto_LUKS",
        usage: Usage::Crypto,
        uuid,
    }))
}

/// `long_magic`: one of the strings that say FAT was found, rather than just the start of a boot sector.
fn fat_valid_superblock(b: &[u8], long_magic: bool) -> bool {
    if !long_magic
        && (b[510..512] != [0x55, 0xaa] || matches!(&b[54..62], b"JFS     " | b"HPFS    "))
    {
        return false;
    }
    let (cluster_size, reserved, fats, media) = (b[13], le16(b, 14), b[16], b[21]);
    if fats == 0
        || reserved == 0
        || !(media >= 0xf8 || media == 0xf0)
        || !cluster_size.is_power_of_two()
    {
        return false;
    }
    let sector_size = le16(b, 11);
    if !sector_size.is_power_of_two() || !(512..=4096).contains(&sector_size) {
        return false;
    }
    let sect_count = match le16(b, 19) {
        0 => le32(b, 32),
        n => n.into(),
    };
    let (fat16_length, fat32_length) = (le16(b, 22), le32(b, 36));
    let fat_length = if fat16_length == 0 {
        fat32_length
    } else {
        fat16_length.into()
    };
    let fat_size = fat_length.wrapping_mul(fats.into());
    let dir_size =
        (u32::from(le16(b, 17)) * 32 + u32::from(sector_size) - 1) / u32::from(sector_size);
    let used = u32::from(reserved)
        .wrapping_add(fat_size)
        .wrapping_add(dir_size);
    let cluster_count = sect_count.wrapping_sub(used) / u32::from(cluster_size);
    let max_count = if fat16_length == 0 && fat32_length != 0 {
        0x0fff_fff6
    } else if cluster_count > 0xff4 {
        0xfff4
    } else {
        0xff4
    };
    // BitLocker has a FAT-like boot sector.
    cluster_count <= max_count && &b[3..11] != b"-FVE-FS-"
}

fn probe_vfat(p: &Probe) -> Result<Option<Superblock>> {
    let Some(b) = p.read(0, 512)? else {
        return Ok(None);
    };
    let long_magic = b[0x52..].starts_with(b"MSWIN")
        || b[0x52..].starts_with(b"FAT32   ")
        || b[0x36..].starts_with(b"MSDOS")
        || [b"FAT16   ", b"FAT12   ", b"FAT     "]
            .iter()
            .any(|m| b[0x36..].starts_with(*m));
    if !long_magic && !matches!(b[0], 0xeb | 0xe9) && b[510..512] != [0x55, 0xaa]
        || !fat_valid_superblock(&b, long_magic)
    {
        return Ok(None);
    }
    let fsinfo_sector = le16(&b, 48);
    if le16(&b, 22) == 0 && le32(&b, 36) != 0 && fsinfo_sector != 0 {
        let Some(i) = p.read(u64::from(fsinfo_sector) * u64::from(le16(&b, 11)), 512)? else {
            return Ok(None);
        };
        if !matches!(&i[..4], b"RRaA" | b"RRdA" | b"\0\0\0\0")
            || !matches!(&i[484..488], b"rrAa" | b"\0\0\0\0")
        {
            return Ok(None);
        }
    }
    Ok(Some(Superblock {
        kind: "vfat",
        usage: Usage::Filesystem,
        uuid: None,
    }))
}

fn probe_swap(p: &Probe) -> Result<Option<Superblock>> {
    for page_size in [0x1000, 0x2000, 0x4000, 0x8000, 0x10000] {
        let Some(magic) = p.read(page_size - 10, 10)? else {
            continue;
        };
        let v1 = match magic.as_slice() {
            b"SWAPSPACE2" => true,
            b"SWAP-SPACE" => false,
            _ => continue,
        };
        // TuxOnIce keeps the signature while there is a hibernation image.
        if p.has_magic(0, b"\xed\xc3\x02\xe9\x98\x56\xe5\x0c")? {
            return Ok(None);
        }
        let mut uuid = None;
        if v1 {
            // Of the header at 1024: version, last page, bad pages, UUID, label, padding.
            let Some(h) = p.read(1024, 44 + 34 * 4)? else {
                return Ok(None);
            };
            if le32(&h, 0) != 1 && be32(&h, 0) != 1 || le32(&h, 4) == 0 {
                return Ok(None);
            }
            if le32(&h, 44 + 32 * 4) == 0 && le32(&h, 44 + 33 * 4) == 0 {
                uuid = Some(id_at(&h, 12)).filter(|u| !u.is_null());
            }
        }
        return Ok(Some(Superblock {
            kind: "swap",
            usage: Usage::Other,
            uuid,
        }));
    }
    Ok(None)
}

fn probe_xfs(p: &Probe) -> Result<Option<Superblock>> {
    let Some(b) = p.read(0, 512)? else {
        return Ok(None);
    };
    if &b[..4] != b"XFSB" {
        return Ok(None);
    }
    let (block_size, dblocks, rextsize) = (be32(&b, 4), be64(&b, 8), be32(&b, 80));
    let (agblocks, agcount, version) = (be32(&b, 84), be32(&b, 88), be16(&b, 100));
    let (sector_size, inode_size) = (be16(&b, 102), be16(&b, 104));
    let (block_log, sector_log, inode_log, inop_block_log, imax_pct) =
        (b[120], b[121], b[122], b[123], b[127]);
    let rextent = rextsize.wrapping_mul(block_size);
    let max_dblocks = u64::from(agcount) * u64::from(agblocks);
    let min_dblocks = u64::from(agcount.wrapping_sub(1)) * u64::from(agblocks) + 64;
    if agcount == 0
        || !(9..=15).contains(&sector_log)
        || u32::from(sector_size) != 1 << sector_log
        || !(9..=16).contains(&block_log)
        || block_size != 1 << block_log
        || !(8..=11).contains(&inode_log)
        || u32::from(inode_size) != 1 << inode_log
        || block_log.checked_sub(inode_log) != Some(inop_block_log)
        || !(4 * 1024..=1024 * 1024 * 1024).contains(&rextent)
        || imax_pct > 100
        || dblocks == 0
        || !(min_dblocks..=max_dblocks).contains(&dblocks)
    {
        return Ok(None);
    }
    if version & 0x0f == 5 {
        // XFS_SB_VERSION_MOREBITSBIT and XFS_SB_VERSION2_CRCBIT
        if version & 0x8000 == 0 || be32(&b, 200) & 0x100 == 0 {
            return Ok(None);
        }
        let Some(sector) = p.read(0, sector_size.into())? else {
            return Ok(None);
        };
        if !crc_excluding(&CRC32C, &sector, 224) != le32(&b, 224) {
            return Ok(None);
        }
    }
    found("xfs", id_at(&b, 32))
}

fn probe_ext(p: &Probe, kind: &'static str) -> Result<Option<Superblock>> {
    const COMPAT_HAS_JOURNAL: u32 = 0x4;
    const INCOMPAT_RECOVER: u32 = 0x4;
    const INCOMPAT_JOURNAL_DEV: u32 = 0x8;
    /// FILETYPE and META_BG.
    const INCOMPAT_EXT2: u32 = 0x2 | 0x10;
    const INCOMPAT_EXT3: u32 = INCOMPAT_EXT2 | INCOMPAT_RECOVER;
    /// SPARSE_SUPER, LARGE_FILE and BTREE_DIR.
    const RO_COMPAT_EXT2: u32 = 0x1 | 0x2 | 0x4;
    const RO_COMPAT_METADATA_CSUM: u32 = 0x400;
    const FLAGS_TEST_FILESYS: u32 = 0x4;

    let read = || p.read(1024, 1024);
    let Some(mut b) = read()? else {
        return Ok(None);
    };
    if le16(&b, 56) != 0xef53 {
        return Ok(None);
    }
    if le32(&b, 100) & RO_COMPAT_METADATA_CSUM != 0 {
        let valid = |b: &[u8]| crc(&CRC32C, !0, &b[..1020]) == le32(b, 1020);
        if !valid(&b) {
            // It may have been written to while it was read.
            let Some(again) = read()? else {
                return Ok(None);
            };
            if !valid(&again) {
                return Ok(None);
            }
            b = again;
        }
    } else if le32(&b, 24) >= 256 {
        return Ok(None);
    }

    let (compat, incompat, ro_compat) = (le32(&b, 92), le32(&b, 96), le32(&b, 100));
    let journal = compat & COMPAT_HAS_JOURNAL != 0;
    let matches = match kind {
        "ext2" => !journal && ro_compat & !RO_COMPAT_EXT2 == 0 && incompat & !INCOMPAT_EXT2 == 0,
        "ext3" => journal && ro_compat & !RO_COMPAT_EXT2 == 0 && incompat & !INCOMPAT_EXT3 == 0,
        _ => {
            incompat & INCOMPAT_JOURNAL_DEV == 0
                && (ro_compat & !RO_COMPAT_EXT2 != 0 || incompat & !INCOMPAT_EXT3 != 0)
                && le32(&b, 352) & FLAGS_TEST_FILESYS == 0
        }
    };
    if matches {
        found(kind, id_at(&b, 104))
    } else {
        Ok(None)
    }
}

fn probe_iso9660(p: &Probe) -> Result<Option<Superblock>> {
    if !p.has_magic(0x8001, b"CD001")? && !p.has_magic(0x8009, b"CDROM")? {
        return Ok(None);
    }
    Ok(Some(Superblock {
        kind: "iso9660",
        usage: Usage::Filesystem,
        uuid: None,
    }))
}

fn probe_squashfs(p: &Probe) -> Result<Option<Superblock>> {
    let Some(b) = p.read(0, 96)? else {
        return Ok(None);
    };
    if &b[..4] != b"hsqs" || le16(&b, 28) < 4 {
        return Ok(None);
    }
    Ok(Some(Superblock {
        kind: "squashfs",
        usage: Usage::Filesystem,
        uuid: None,
    }))
}

fn probe_btrfs(p: &Probe) -> Result<Option<Superblock>> {
    if !p.has_magic(0x10040, b"_BHRfS_M")? {
        return Ok(None);
    }
    let Some(b) = p.read(0x10000, 4096)? else {
        return Ok(None);
    };
    let data = &b[32..];
    let valid = match le16(&b, 196) {
        0 => !crc(&CRC32C, !0, data) == le32(&b, 0),
        1 => xxh64(data) == le64(&b, 0),
        2 => sha256_direct(data) == b[..32],
        // libblkid trusts what it does not know.
        _ => true,
    };
    // No sector size.
    if !valid || le32(&b, 144) == 0 {
        return Ok(None);
    }
    found("btrfs", id_at(&b, 32))
}

/// XXH64 with the seed 0.
fn xxh64(data: &[u8]) -> u64 {
    const P1: u64 = 0x9e37_79b1_85eb_ca87;
    const P2: u64 = 0xc2b2_ae3d_27d4_eb4f;
    const P3: u64 = 0x1656_67b1_9e37_79f9;
    const P4: u64 = 0x85eb_ca77_c2b2_ae63;
    const P5: u64 = 0x27d4_eb2f_1656_67c5;
    let round = |acc: u64, x: u64| {
        acc.wrapping_add(x.wrapping_mul(P2))
            .rotate_left(31)
            .wrapping_mul(P1)
    };

    let (stripes, mut rest) = data.as_chunks::<32>();
    let mut h = if data.len() >= 32 {
        let mut v = [P1.wrapping_add(P2), P2, 0, P1.wrapping_neg()];
        for s in stripes {
            for (i, v) in v.iter_mut().enumerate() {
                *v = round(*v, le64(s, i * 8));
            }
        }
        let h = v[0].rotate_left(1).wrapping_add(v[1].rotate_left(7));
        let h = h
            .wrapping_add(v[2].rotate_left(12))
            .wrapping_add(v[3].rotate_left(18));
        v.iter().fold(h, |h, v| {
            (h ^ round(0, *v)).wrapping_mul(P1).wrapping_add(P4)
        })
    } else {
        P5
    };
    h = h.wrapping_add(data.len() as u64);
    while rest.len() >= 8 {
        h = (h ^ round(0, le64(rest, 0)))
            .rotate_left(27)
            .wrapping_mul(P1)
            .wrapping_add(P4);
        rest = &rest[8..];
    }
    if rest.len() >= 4 {
        h = (h ^ u64::from(le32(rest, 0)).wrapping_mul(P1))
            .rotate_left(23)
            .wrapping_mul(P2)
            .wrapping_add(P3);
        rest = &rest[4..];
    }
    for b in rest {
        h = (h ^ u64::from(*b).wrapping_mul(P5))
            .rotate_left(11)
            .wrapping_mul(P1);
    }
    h = (h ^ h >> 33).wrapping_mul(P2);
    h = (h ^ h >> 29).wrapping_mul(P3);
    h ^ h >> 32
}

fn exfat_valid_superblock(p: &Probe, b: &[u8]) -> Result<bool> {
    let (fat_offset, fat_length, heap_offset) = (le32(b, 80), le32(b, 84), le32(b, 88));
    let (cluster_count, root_cluster) = (le32(b, 92), le32(b, 96));
    let (sector_shift, cluster_shift, fats) = (b[108], b[109], b[110]);
    let fats_length = fat_length.wrapping_mul(fats.into());
    if b[510..512] != [0x55, 0xaa]
        || &b[..3] != b"\xeb\x76\x90"
        || &b[3..11] != b"EXFAT   "
        || b[11..64].iter().any(|b| *b != 0)
        || !(1..=2).contains(&fats)
        || !(9..=12).contains(&sector_shift)
        || cluster_shift > 25 - sector_shift
        || !(24..=heap_offset.wrapping_sub(fats_length)).contains(&fat_offset)
        || !(fat_offset.wrapping_add(fats_length)..=1 << 31).contains(&heap_offset)
        || !(2..=cluster_count.wrapping_add(1)).contains(&root_cluster)
    {
        return Ok(false);
    }
    let sector_size = 1usize << sector_shift;
    let Some(data) = p.read(0, sector_size * 12)? else {
        return Ok(false);
    };
    // Without the volume flags and the percentage in use, which change all the time.
    let sum = data[..sector_size * 11]
        .iter()
        .enumerate()
        .filter(|(i, _)| !matches!(i, 106 | 107 | 112))
        .fold(0u32, |c, (_, b)| {
            c.rotate_right(1).wrapping_add((*b).into())
        });
    Ok(data[sector_size * 11..]
        .as_chunks::<4>()
        .0
        .iter()
        .all(|c| le32(c, 0) == sum))
}

fn probe_exfat(p: &Probe) -> Result<Option<Superblock>> {
    let Some(b) = p.read(0, 512)? else {
        return Ok(None);
    };
    if &b[3..11] != b"EXFAT   " || !exfat_valid_superblock(p, &b)? {
        return Ok(None);
    }
    Ok(Some(Superblock {
        kind: "exfat",
        usage: Usage::Filesystem,
        uuid: None,
    }))
}

fn probe_f2fs(p: &Probe) -> Result<Option<Superblock>> {
    let Some(b) = p.read(1024, 2048)? else {
        return Ok(None);
    };
    if le32(&b, 0) != 0xf2f5_2010 {
        return Ok(None);
    }
    // The layout of version 1.0 is not known.
    if (le16(&b, 4), le16(&b, 6)) == (1, 0) {
        return found("f2fs", Id128::NULL);
    }
    let checksum_offset = le32(&b, 32);
    if checksum_offset != 0 {
        if !checksum_offset.is_multiple_of(4) || checksum_offset > 4096 - 4 {
            return Ok(None);
        }
        let n = checksum_offset as usize;
        let Some(data) = p.read(1024, n + 4)? else {
            return Ok(None);
        };
        if crc(&CRC32, 0xf2f5_2010, &data[..n]) != le32(&data, n) {
            return Ok(None);
        }
    }
    found("f2fs", id_at(&b, 108))
}

fn probe_erofs(p: &Probe) -> Result<Option<Superblock>> {
    let Some(b) = p.read(1024, 128)? else {
        return Ok(None);
    };
    let block_size_bits = b[12];
    if le32(&b, 0) != 0xe0f5_e1e2 || !(9..=16).contains(&block_size_bits) {
        return Ok(None);
    }
    if le32(&b, 8) & 1 != 0 {
        let block_size = 1usize << block_size_bits;
        if block_size <= 1024 {
            return Ok(None);
        }
        let Some(data) = p.read(1024, block_size - 1024)? else {
            return Ok(None);
        };
        if crc_excluding(&CRC32C, &data, 4) != le32(&b, 4) {
            return Ok(None);
        }
    }
    found("erofs", id_at(&b, 48))
}

const MBR_GPT_PARTITION: u8 = 0xee;

struct MbrEntry {
    boot_indicator: u8,
    kind: u8,
    start: u64,
    size: u64,
}

impl MbrEntry {
    fn is_extended(&self) -> bool {
        matches!(self.kind, 0x05 | 0x0f | 0x85)
    }
}

fn mbr_partitions(sector: &[u8]) -> impl Iterator<Item = MbrEntry> {
    sector[446..510]
        .as_chunks::<16>()
        .0
        .iter()
        .map(|e| MbrEntry {
            boot_indicator: e[0],
            kind: e[4],
            start: le32(e, 8).into(),
            size: le32(e, 12).into(),
        })
}

fn utf16_name(b: &[u8]) -> Option<String> {
    let units: Vec<u16> = b
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| le16(c, 0))
        .take_while(|c| *c != 0)
        .collect();
    let name = String::from_utf16_lossy(&units);
    let name = name.trim_end_matches(|c: char| c.is_ascii_whitespace());
    (!name.is_empty()).then(|| name.to_owned())
}

impl Probe<'_> {
    /// `sector` is the first one, whose signature was checked.
    fn probe_dos(&self, sector: &[u8]) -> Result<Option<PartitionTable>> {
        // AIX has its own format there.
        if &sector[..4] == b"\xc9\xc2\xd4\xc1"
            || mbr_partitions(sector).any(|p| !matches!(p.boot_indicator, 0 | 0x80))
            || mbr_partitions(sector).any(|p| p.kind == MBR_GPT_PARTITION)
        {
            return Ok(None);
        }
        // The boot sectors of these end in the same signature.
        if probe_vfat(self)?.is_some()
            || probe_exfat(self)?.is_some()
            || &sector[3..11] == b"NTFS    "
        {
            return Ok(None);
        }

        let factor = u64::from(self.sector_size / 512);
        let mut partitions = Vec::new();
        let partition = |partno, start, size, p: &MbrEntry| Partition {
            partno,
            start,
            size,
            kind: PartitionType::Mbr(p.kind),
            flags: p.boot_indicator.into(),
            uuid: None,
            name: None,
        };
        for (i, p) in mbr_partitions(sector).enumerate() {
            if p.size != 0 {
                partitions.push(partition(
                    i as u32 + 1,
                    p.start * factor,
                    p.size * factor,
                    &p,
                ));
            }
        }

        let mut partno = 5;
        for extended in mbr_partitions(sector).filter(|p| p.size != 0 && p.is_extended()) {
            let (first, end) = (
                extended.start * factor,
                (extended.start + extended.size) * factor,
            );
            if first == 0 {
                continue;
            }
            let (mut at, mut at_size) = (first, extended.size * factor);
            // A chain of sectors that each have a partition and a link to the next one, both optional.
            let mut without_data = 0;
            while without_data < 100 {
                without_data += 1;
                let Some(sector) = self.read(at * 512, 512)? else {
                    break;
                };
                if sector[510..512] != [0x55, 0xaa] {
                    break;
                }
                for (i, p) in mbr_partitions(&sector).enumerate() {
                    let (offset, size) = (p.start * factor, p.size * factor);
                    let start = at + offset;
                    if size == 0
                        || p.is_extended()
                        || start + size > end
                        || i >= 2 && offset + size > at_size
                        || partitions.iter().any(|q: &Partition| q.start == start)
                    {
                        continue;
                    }
                    partitions.push(partition(partno, start, size, &p));
                    partno += 1;
                    without_data = 0;
                }
                let next = mbr_partitions(&sector)
                    .find(|p| p.size != 0 && p.is_extended() && p.start != 0);
                let Some(next) = next else { break };
                let (start, size) = (first + next.start * factor, next.size * factor);
                if start + size > end || start <= at {
                    break;
                }
                (at, at_size) = (start, size);
            }
        }
        Ok(Some(PartitionTable {
            kind: "dos",
            uuid: None,
            partitions,
        }))
    }

    /// The header and the partition entries, if all is valid.
    fn gpt_header(&self, lba: u64, last_lba: u64) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        let ssz = u64::from(self.sector_size);
        let Some(h) = self.read(lba * ssz, ssz as usize)? else {
            return Ok(None);
        };
        let header_size = le32(&h, 12) as usize;
        if &h[..8] != b"EFI PART" || header_size > h.len() || header_size < 92 {
            return Ok(None);
        }
        if !crc_excluding(&CRC32, &h[..header_size], 16) != le32(&h, 16) || le64(&h, 24) != lba {
            return Ok(None);
        }
        let (first_usable, last_usable) = (le64(&h, 40), le64(&h, 48));
        if last_usable < first_usable || first_usable > last_lba || last_usable > last_lba {
            return Ok(None);
        }
        if first_usable < lba && lba < last_usable {
            return Ok(None);
        }
        let (n_entries, entry_size) = (le32(&h, 80), le32(&h, 84));
        let entries_size = u64::from(n_entries) * u64::from(entry_size);
        if entries_size == 0 || entries_size >= u32::MAX.into() || entry_size != 128 {
            return Ok(None);
        }
        let Some(entries_at) = le64(&h, 72).checked_mul(ssz) else {
            return Ok(None);
        };
        let Some(entries) = self.read(entries_at, entries_size as usize)? else {
            return Ok(None);
        };
        if !crc(&CRC32, !0, &entries) != le32(&h, 88) {
            return Ok(None);
        }
        Ok(Some((h, entries)))
    }

    fn probe_gpt(&self) -> Result<Option<PartitionTable>> {
        let Some(last_lba) = (self.size / u64::from(self.sector_size)).checked_sub(1) else {
            return Ok(None);
        };
        let header = match self.gpt_header(1, last_lba)? {
            Some(h) => Some(h),
            None => self.gpt_header(last_lba, last_lba)?,
        };
        let Some((h, entries)) = header else {
            return Ok(None);
        };

        let factor = u64::from(self.sector_size / 512);
        let (first_usable, last_usable) = (le64(&h, 40), le64(&h, 48));
        let partitions = entries
            .as_chunks::<128>()
            .0
            .iter()
            .zip(1..)
            .filter(|(e, _)| e[..16].iter().any(|b| *b != 0))
            .filter_map(|(e, partno)| {
                let (start, end) = (le64(e, 32), le64(e, 40));
                let size = end.wrapping_sub(start).wrapping_add(1);
                if start < first_usable || end > last_usable {
                    return None;
                }
                Some(Partition {
                    partno,
                    start: start.wrapping_mul(factor),
                    size: size.wrapping_mul(factor),
                    kind: PartitionType::Gpt(guid_at(e, 0)),
                    flags: le64(e, 48),
                    uuid: Some(guid_at(e, 16)),
                    name: utf16_name(&e[56..]),
                })
            })
            .collect();
        Ok(Some(PartitionTable {
            kind: "gpt",
            uuid: Some(guid_at(&h, 56)),
            partitions,
        }))
    }
}

/// `BLKFLSBUF`: disks and their partitions have separate caches, so that what was written to one is not
/// necessarily seen through the other.
pub(crate) fn flush_block_cache(fd: BorrowedFd) -> Result {
    const BLKFLSBUF: libc::Ioctl = 0x1261;
    // SAFETY: takes no pointer.
    Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), BLKFLSBUF, 0) }).map(drop)
}

#[cfg(test)]
#[path = "tests/blkid_util.rs"]
mod tests;
