use super::prelude::*;

fn probe_drbdmanage(pr: &mut Probe<'_>, _: &Magic) -> Result<bool> {
    let Some(header) = pr.buffer(0, 44)? else {
        return Ok(false);
    };
    let id = &header[11..43];
    if !id.iter().all(u8::is_ascii_hexdigit) || header[43] != b'\n' {
        return Ok(false);
    }
    pr.set_text_uuid(id);
    let Some(persistence) = pr.buffer(0x1000, 8)? else {
        return Ok(false);
    };
    if persistence.starts_with(b"\x1a\xdb\x98\xa2") {
        pr.set_version(persistence.be32(4).cast_signed().to_string());
    }
    Ok(true)
}

pub(super) static DRBDMANAGE: IdInfo = IdInfo::new(
    "drbdmanage_control_volume",
    Usage::OTHER,
    probe_drbdmanage,
    &[Magic::new(b"$DRBDmgr=q", 0, 0)],
)
.min_size(64 * 1024);
