use super::prelude::*;

const SPARE_OFFSET: u64 = 0x2200;

fn probe_hpfs(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(sb) = pr.superblock(mag, 9)? else {
        return Ok(false);
    };
    let version = sb[8];
    let Some(spare) = pr.buffer(SPARE_OFFSET, 8)? else {
        return Ok(false);
    };
    if !spare.starts_with(b"\x49\x18\x91\xf9") {
        return Ok(false);
    }
    let Some(boot) = pr.buffer(0, 512)? else {
        return Ok(false);
    };
    let signature = boot[38];
    if boot[510..] == [0x55, 0xaa] && boot[54..].starts_with(b"HPFS") && signature == 0x28 {
        pr.set_label(&boot[43..54]);
        let serial = &boot[39..43];
        let text = format!("{:04X}-{:04X}", serial.le16(2), serial.le16(0));
        pr.set_formatted_uuid(serial, text);
    }
    pr.set_version(version.to_string());
    pr.set_fsblocksize(512);
    pr.set_block_size(512);
    Ok(true)
}

pub(super) static HPFS: IdInfo = IdInfo::new(
    "hpfs",
    Usage::FILESYSTEM,
    probe_hpfs,
    &[Magic::new(b"\x49\xe8\x95\xf9", 8, 0)],
);
