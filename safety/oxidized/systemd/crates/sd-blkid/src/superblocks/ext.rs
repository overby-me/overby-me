use super::prelude::*;
use crate::checksum::crc32c;
use crate::probe::Bytes;

const SB_OFFSET: u64 = 1024;
const SB_SIZE: u64 = 1024;
const CHECKSUM_AT: usize = 1020;

const COMPAT_HAS_JOURNAL: u32 = 0x4;
const INCOMPAT_FILETYPE: u32 = 0x2;
const INCOMPAT_RECOVER: u32 = 0x4;
const INCOMPAT_JOURNAL_DEV: u32 = 0x8;
const INCOMPAT_META_BG: u32 = 0x10;
const INCOMPAT_64BIT: u32 = 0x80;
const RO_COMPAT_SPARSE_SUPER: u32 = 0x1;
const RO_COMPAT_LARGE_FILE: u32 = 0x2;
const RO_COMPAT_BTREE_DIR: u32 = 0x4;
const RO_COMPAT_METADATA_CSUM: u32 = 0x400;
const FLAGS_TEST_FILESYS: u32 = 0x4;

const EXT2_INCOMPAT: u32 = INCOMPAT_FILETYPE | INCOMPAT_META_BG;
const EXT3_INCOMPAT: u32 = EXT2_INCOMPAT | INCOMPAT_RECOVER;
/// Of ext3 as well
const EXT2_RO_COMPAT: u32 = RO_COMPAT_SPARSE_SUPER | RO_COMPAT_LARGE_FILE | RO_COMPAT_BTREE_DIR;

struct Super {
    b: Bytes,
    compat: u32,
    incompat: u32,
    ro_compat: u32,
}

impl Super {
    fn is_test(&self) -> bool {
        self.b.le32(352) & FLAGS_TEST_FILESYS != 0
    }
}

fn read_super(pr: &mut Probe<'_>) -> Result<Option<Super>> {
    let Some(mut b) = pr.buffer(SB_OFFSET, SB_SIZE)? else {
        return Ok(None);
    };
    if b.le32(100) & RO_COMPAT_METADATA_CSUM != 0 {
        let sum = |b: &Bytes| (crc32c(!0, &b[..CHECKSUM_AT]), b.le32(CHECKSUM_AT));
        let (is, expected) = sum(&b);
        if !pr.verify_checksum(is, expected) {
            // While it is mounted the kernel may have written half of it to its cache.
            pr.forget_buffers();
            let Some(again) = pr.buffer_direct(SB_OFFSET, SB_SIZE)? else {
                return Ok(None);
            };
            let (is, expected) = sum(&again);
            if !pr.verify_checksum(is, expected) {
                return Ok(None);
            }
            b = again;
        }
    } else if b.le32(24) >= 256 {
        return Ok(None);
    }
    Ok(Some(Super {
        compat: b.le32(92),
        incompat: b.le32(96),
        ro_compat: b.le32(100),
        b,
    }))
}

fn set_info(pr: &mut Probe<'_>, version: u8, sb: &Super) {
    let b = &sb.b;
    pr.set_label_if_any(&b[120..136]);
    pr.set_uuid(&b.bytes(104));
    if sb.compat & COMPAT_HAS_JOURNAL != 0 {
        pr.set_uuid_as("EXT_JOURNAL", &b.bytes(208));
    }
    if version != 2 && pr.wants(SuperblockFlags::SECTYPE) && sb.incompat & !EXT2_INCOMPAT == 0 {
        pr.set_value("SEC_TYPE", "ext2");
    }
    pr.set_version(format!("{}.{}", b.le32(76), b.le16(62)));
    let (log_block_size, blocks) = (b.le32(24), u64::from(b.le32(4)));
    let mut block_size = 0;
    if log_block_size < 32 {
        block_size = 1024 << log_block_size;
        pr.set_fsblocksize(block_size);
        pr.set_block_size(block_size);
    }
    let blocks_high = if sb.incompat & INCOMPAT_64BIT != 0 {
        u64::from(b.le32(336)) << 32
    } else {
        0
    };
    pr.set_fslastblock(blocks | blocks_high);
    pr.set_fssize(u64::from(block_size) * blocks);
}

/// Reads the superblock, and reports what is in it if it is of the right version.
fn probe_if(pr: &mut Probe<'_>, version: u8, matches: fn(&Super) -> bool) -> Result<bool> {
    let Some(sb) = read_super(pr)?.filter(matches) else {
        return Ok(false);
    };
    set_info(pr, version, &sb);
    Ok(true)
}

fn probe_jbd(pr: &mut Probe<'_>, _: &Magic) -> Result<bool> {
    let Some(sb) = read_super(pr)?.filter(|sb| sb.incompat & INCOMPAT_JOURNAL_DEV != 0) else {
        return Ok(false);
    };
    set_info(pr, 2, &sb);
    pr.set_uuid_as("LOGUUID", &sb.b.bytes(104));
    Ok(true)
}

fn probe_ext2(pr: &mut Probe<'_>, _: &Magic) -> Result<bool> {
    probe_if(pr, 2, |sb| {
        sb.compat & COMPAT_HAS_JOURNAL == 0
            && sb.ro_compat & !EXT2_RO_COMPAT == 0
            && sb.incompat & !EXT2_INCOMPAT == 0
    })
}

fn probe_ext3(pr: &mut Probe<'_>, _: &Magic) -> Result<bool> {
    probe_if(pr, 3, |sb| {
        sb.compat & COMPAT_HAS_JOURNAL != 0
            && sb.ro_compat & !EXT2_RO_COMPAT == 0
            && sb.incompat & !EXT3_INCOMPAT == 0
    })
}

fn probe_ext4dev(pr: &mut Probe<'_>, _: &Magic) -> Result<bool> {
    probe_if(pr, 4, |sb| {
        sb.incompat & INCOMPAT_JOURNAL_DEV == 0 && sb.is_test()
    })
}

fn probe_ext4(pr: &mut Probe<'_>, _: &Magic) -> Result<bool> {
    probe_if(pr, 4, |sb| {
        let is_ext3 = sb.ro_compat & !EXT2_RO_COMPAT == 0 && sb.incompat & !EXT3_INCOMPAT == 0;
        sb.incompat & INCOMPAT_JOURNAL_DEV == 0 && !is_ext3 && !sb.is_test()
    })
}

const MAGICS: &[Magic] = &[Magic::new(b"\x53\xef", 1, 56)];

pub(super) static JBD: IdInfo = IdInfo::new("jbd", Usage::OTHER, probe_jbd, MAGICS);
pub(super) static EXT2: IdInfo = IdInfo::new("ext2", Usage::FILESYSTEM, probe_ext2, MAGICS);
pub(super) static EXT3: IdInfo = IdInfo::new("ext3", Usage::FILESYSTEM, probe_ext3, MAGICS);
pub(super) static EXT4: IdInfo = IdInfo::new("ext4", Usage::FILESYSTEM, probe_ext4, MAGICS);
pub(super) static EXT4DEV: IdInfo =
    IdInfo::new("ext4dev", Usage::FILESYSTEM, probe_ext4dev, MAGICS);
