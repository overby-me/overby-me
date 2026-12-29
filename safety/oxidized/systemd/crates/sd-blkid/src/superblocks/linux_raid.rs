use super::prelude::*;

const MD_RESERVED_BYTES: u64 = 0x10000;
const MD_SB_MAGIC: u32 = 0xa92b_4efc;

/// Version 0.90, whose superblock has the byte order of the machine that made it.
fn probe_raid0(pr: &mut Probe<'_>, off: u64) -> Result<bool> {
    let Some(sb) = pr.buffer(off, 64)? else {
        return Ok(false);
    };
    let big = sb.be32(0) == MD_SB_MAGIC;
    if !big && sb.le32(0) != MD_SB_MAGIC {
        return Ok(false);
    }
    let field = |at| if big { sb.be32(at) } else { sb.le32(at) };
    let (major, minor, patch) = (field(4), field(8), field(12));
    let size = u64::from(field(32)) << 10;
    let mut uuid = [0; 16];
    uuid[..4].copy_from_slice(&field(20).to_be_bytes());
    if minor >= 90 {
        for (i, at) in [52, 56, 60].into_iter().enumerate() {
            uuid[4 + i * 4..][..4].copy_from_slice(&field(at).to_be_bytes());
        }
    }
    if pr.size < size + MD_RESERVED_BYTES || off < size {
        return Ok(false);
    }
    // At the end of the last partition it is in the same place as at the end of the disk.
    if (pr.is_regular_file() || pr.is_wholedisk())
        && crate::partitions::is_covered(pr, off - size, size + MD_RESERVED_BYTES)
    {
        return Ok(false);
    }
    pr.set_version(format!("{major}.{minor}.{patch}"));
    pr.set_uuid(&uuid);
    pr.set_magic(off, &sb[..4]);
    Ok(true)
}

fn raid1_verify_checksum(pr: &mut Probe<'_>, off: u64, sb: &[u8]) -> bool {
    let len = 256 + u64::from(sb.le32(220)) * 2;
    // Too long a list of devices is accepted, so libblkid does not compare anything then.
    let Ok(Some(data)) = pr.buffer(off, len) else {
        return true;
    };
    let expected = sb.le32(216);
    let (words, rest) = data.as_chunks::<4>();
    let mut sum = words.iter().fold(0u64, |sum, w| {
        sum.wrapping_add(u32::from_le_bytes(*w).into())
    });
    if rest.len() == 2 {
        sum = sum.wrapping_add(rest.le16(0).into());
    }
    sum = sum.wrapping_sub(expected.into());
    pr.verify_checksum((sum >> 32) + (sum & 0xffff_ffff), expected.into())
}

fn probe_raid1(pr: &mut Probe<'_>, off: u64) -> Result<bool> {
    let Some(sb) = pr.buffer(off, 256)? else {
        return Ok(false);
    };
    if sb.le32(0) != MD_SB_MAGIC
        || sb.le32(4) != 1
        || sb.le64(144) != off >> 9
        || !raid1_verify_checksum(pr, off, &sb)
    {
        return Ok(false);
    }
    pr.set_uuid(&sb.bytes(16));
    pr.set_uuid_as("UUID_SUB", &sb.bytes(168));
    pr.set_label(&sb[32..64]);
    pr.set_magic(off, &sb[..4]);
    Ok(true)
}

fn probe_raid(pr: &mut Probe<'_>, _: &Magic) -> Result<bool> {
    if pr.size > MD_RESERVED_BYTES {
        let end = pr.size & !(MD_RESERVED_BYTES - 1);
        if probe_raid0(pr, end - MD_RESERVED_BYTES)? {
            return Ok(true);
        }
        let end = pr.size & !(0x1000 - 1);
        if probe_raid1(pr, end - 0x2000)? {
            pr.set_version("1.0");
            return Ok(true);
        }
    }
    for (off, version) in [(0, "1.1"), (0x1000, "1.2")] {
        if probe_raid1(pr, off)? {
            pr.set_version(version);
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) static LINUX_RAID: IdInfo =
    IdInfo::new("linux_raid_member", Usage::RAID, probe_raid, &[]);
