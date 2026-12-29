use super::prelude::*;

fn probe_reiser(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(sb) = pr.superblock(mag, 116)? else {
        return Ok(false);
    };
    let (block_size, journal_block) = (u32::from(sb.le16(44)), sb.le32(12));
    // One that is within the journal is that of a file system in an image on this one.
    if block_size < 512 || mag.kboff / i64::from(block_size >> 9) > i64::from(journal_block / 2) {
        return Ok(false);
    }
    let version = mag.magic[6];
    if matches!(version, b'2' | b'3') {
        pr.set_label_if_any(&sb[100..116]);
        pr.set_uuid(&sb.bytes(84));
    }
    pr.set_version(match version {
        b'3' => "JR",
        b'2' => "3.6",
        _ => "3.5",
    });
    pr.set_fsblocksize(block_size);
    pr.set_block_size(block_size);
    Ok(true)
}

fn probe_reiser4(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(sb) = pr.superblock(mag, 60)? else {
        return Ok(false);
    };
    let block_size = u32::from(sb[19]) * 256;
    if block_size < 512 {
        return Ok(false);
    }
    pr.set_label_if_any(&sb[36..52]);
    pr.set_uuid(&sb.bytes(20));
    pr.set_version("4");
    pr.set_fsblocksize(block_size);
    pr.set_block_size(block_size);
    Ok(true)
}

const MIN_SIZE: u64 = 128 * 1024;

pub(super) static REISERFS: IdInfo = IdInfo::new(
    "reiserfs",
    Usage::FILESYSTEM,
    probe_reiser,
    &[
        Magic::new(b"ReIsErFs", 8, 0x34),
        Magic::new(b"ReIsEr2Fs", 64, 0x34),
        Magic::new(b"ReIsEr3Fs", 64, 0x34),
        Magic::new(b"ReIsErFs", 64, 0x34),
        Magic::new(b"ReIsErFs", 8, 20),
    ],
)
.min_size(MIN_SIZE);
pub(super) static REISER4: IdInfo = IdInfo::new(
    "reiser4",
    Usage::FILESYSTEM,
    probe_reiser4,
    &[Magic::new(b"ReIsEr4", 64, 0)],
)
.min_size(MIN_SIZE);
