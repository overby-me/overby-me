use super::prelude::*;

const MIN_SIZE: u64 = 14000 * 1024;

fn probe_ocfs(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let offset = pr.magic_offset(mag);
    let Some(header) = pr.buffer(offset, 266)? else {
        return Ok(false);
    };
    let Some(volume) = pr.buffer(offset + 512, 132)? else {
        return Ok(false);
    };
    let (minor, major) = (header.le32(0), header.le32(4));
    match major {
        1 => pr.set_value("SEC_TYPE", "ocfs1"),
        9.. => pr.set_value("SEC_TYPE", "ntocfs"),
        _ => {}
    }
    let label_len = usize::from(volume.le16(112));
    if label_len < 64 {
        pr.set_label(&volume[48..48 + label_len]);
    }
    let mount_len = usize::from(header.le16(264));
    if mount_len < 128 {
        pr.set_value("MOUNT", &header[136..136 + mount_len]);
    }
    pr.set_uuid(&volume.bytes(114));
    pr.set_version(format!("{major}.{minor}"));
    Ok(true)
}

fn probe_ocfs2(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(sb) = pr.superblock(mag, 352)? else {
        return Ok(false);
    };
    pr.set_label(&sb[272..336]);
    pr.set_uuid(&sb.bytes(336));
    pr.set_version(format!("{}.{}", sb.le16(192), sb.le16(194)));
    let block_size_bits = sb.le32(248);
    if block_size_bits < 32 {
        pr.set_fsblocksize(1 << block_size_bits);
        pr.set_block_size(1 << block_size_bits);
    }
    Ok(true)
}

fn probe_oracleasm(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(label) = pr.superblock(mag, 64)? else {
        return Ok(false);
    };
    pr.set_label(&label[40..64]);
    Ok(true)
}

pub(super) static OCFS: IdInfo = IdInfo::new(
    "ocfs",
    Usage::FILESYSTEM,
    probe_ocfs,
    &[Magic::new(b"OracleCFS", 8, 0)],
)
.min_size(MIN_SIZE);
pub(super) static OCFS2: IdInfo = IdInfo::new(
    "ocfs2",
    Usage::FILESYSTEM,
    probe_ocfs2,
    &[
        Magic::new(b"OCFSV2", 1, 0),
        Magic::new(b"OCFSV2", 2, 0),
        Magic::new(b"OCFSV2", 4, 0),
        Magic::new(b"OCFSV2", 8, 0),
    ],
)
.min_size(MIN_SIZE);
pub(super) static ORACLEASM: IdInfo = IdInfo::new(
    "oracleasm",
    Usage::FILESYSTEM,
    probe_oracleasm,
    &[Magic::new(b"ORCLDISK", 0, 32)],
);
