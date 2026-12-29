use super::prelude::*;

/// The first fields are in little endian, and there are only three dashes.
fn format_uuid(id: &[u8]) -> String {
    format!(
        "{:08x}-{:08x}-{:04x}-{:04x}{:08x}",
        id.le32(0),
        id.le32(4),
        id.le16(8),
        id.be16(10),
        id.be32(12)
    )
}

fn probe_vmfs_fs(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(header) = pr.superblock(mag, 157)? else {
        return Ok(false);
    };
    let (version, id) = (header[8], &header[9..25]);
    pr.set_formatted_uuid(id, format_uuid(id));
    pr.set_label(&header[29..157]);
    pr.set_version(version.to_string());
    Ok(true)
}

fn probe_vmfs_volume(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(header) = pr.superblock(mag, 146)? else {
        return Ok(false);
    };
    pr.set_value("UUID_SUB", format_uuid(&header[130..146]));
    pr.set_version(header.le32(4).to_string());
    if let Ok(Some(id)) = pr.buffer(1024 * 1024 + 512 + 20, 35) {
        pr.set_text_uuid(&id);
    }
    Ok(true)
}

pub(super) static VMFS: IdInfo = IdInfo::new(
    "VMFS",
    Usage::FILESYSTEM,
    probe_vmfs_fs,
    &[Magic::new(b"\x5e\xf1\xab\x2f", 2048, 0)],
);
pub(super) static VMFS_VOLUME: IdInfo = IdInfo::new(
    "VMFS_volume_member",
    Usage::RAID,
    probe_vmfs_volume,
    &[Magic::new(b"\x0d\xd0\x01\xc0", 1024, 0)],
);
