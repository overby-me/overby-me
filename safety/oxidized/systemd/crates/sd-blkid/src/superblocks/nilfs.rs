use super::prelude::*;
use crate::checksum::crc32_excluding;

const MAGIC: u16 = 0x3434;
const MAGIC_AT: usize = 6;
const CHECKSUM_AT: usize = 16;
const SB_OFFSET: u64 = 0x400;
const SB_SIZE: u64 = 1024;

fn is_valid(pr: &mut Probe<'_>, sb: &[u8], is_backup: bool) -> bool {
    let len = usize::from(sb.le16(8));
    // The end of a disk is that of its last partition as well.
    let is_of_partition = is_backup && pr.is_wholedisk() && sb.le64(32) != pr.size;
    if sb.le16(MAGIC_AT) != MAGIC
        || is_of_partition
        || !(CHECKSUM_AT + 4..=SB_SIZE as usize).contains(&len)
    {
        return false;
    }
    let sum = crc32_excluding(sb.le32(12), &sb[..len], CHECKSUM_AT, 0);
    pr.verify_checksum(sum, sb.le32(CHECKSUM_AT))
}

fn probe_nilfs2(pr: &mut Probe<'_>, _: &Magic) -> Result<bool> {
    let Some(first) = pr.buffer(SB_OFFSET, SB_SIZE)? else {
        return Ok(false);
    };
    let is_first_valid = is_valid(pr, &first, false);
    let backup_offset = (pr.size / 512 - 8) * 512;
    let backup = match pr.buffer(backup_offset, SB_SIZE) {
        Err(e) if !is_first_valid => return Err(e),
        backup => backup.ok().flatten(),
    };
    let backup = backup.filter(|backup| is_valid(pr, backup, true));

    // The one with the last checkpoint. Both are written in turns.
    let last_checkpoint = |sb: &[u8]| sb.le64(56);
    let (sb, offset) = match backup {
        Some(b) if !is_first_valid || last_checkpoint(&first) > last_checkpoint(&b) => {
            (b, backup_offset)
        }
        _ if is_first_valid => (first, SB_OFFSET),
        _ => return Ok(false),
    };
    pr.set_label_if_any(&sb[168..248]);
    pr.set_uuid(&sb.bytes(152));
    pr.set_version(sb.le32(0).to_string());
    pr.set_magic(offset + MAGIC_AT as u64, &sb[MAGIC_AT..MAGIC_AT + 2]);
    let block_size_log = sb.le32(20);
    if block_size_log <= 6 {
        pr.set_fsblocksize(1024 << block_size_log);
        pr.set_block_size(1024 << block_size_log);
    }
    Ok(true)
}

pub(super) static NILFS2: IdInfo =
    IdInfo::new("nilfs2", Usage::FILESYSTEM, probe_nilfs2, &[]).min_size(1024 * 1024);
