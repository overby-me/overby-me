use super::prelude::*;

const SYSV_MAGIC: u32 = 0xfd18_7e20;
const SYSV_MAGIC_AT: usize = 504;

fn probe_xenix(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(sb) = pr.superblock(mag, 1024)? else {
        return Ok(false);
    };
    pr.set_label(&sb[632..638]);
    Ok(true)
}

fn probe_sysv(pr: &mut Probe<'_>, _: &Magic) -> Result<bool> {
    for offset in [0, 9, 15, 18].map(|block| block * 1024 + 512) {
        let Some(sb) = pr.buffer(offset, 512)? else {
            return Ok(false);
        };
        if sb.le32(SYSV_MAGIC_AT) == SYSV_MAGIC || sb.be32(SYSV_MAGIC_AT) == SYSV_MAGIC {
            pr.set_label(&sb[440..446]);
            let magic = &sb[SYSV_MAGIC_AT..SYSV_MAGIC_AT + 4];
            pr.set_magic(offset + SYSV_MAGIC_AT as u64, magic);
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) static XENIX: IdInfo = IdInfo::new(
    "xenix",
    Usage::FILESYSTEM,
    probe_xenix,
    &[
        Magic::new(b"\x2b\x55\x44", 1, 0x400),
        Magic::new(b"\x44\x55\x2b", 1, 0x400),
    ],
);
pub(super) static SYSV: IdInfo = IdInfo::new("sysv", Usage::FILESYSTEM, probe_sysv, &[]);
