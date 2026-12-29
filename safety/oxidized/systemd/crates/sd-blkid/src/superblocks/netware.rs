use super::prelude::*;

fn probe_netware(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let Some(sb) = pr.superblock(mag, 636)? else {
        return Ok(false);
    };
    pr.set_uuid(&sb.bytes(348));
    pr.set_version(format!("{}.{:02}", sb.le16(8), sb.le16(10)));
    Ok(true)
}

pub(super) static NETWARE: IdInfo = IdInfo::new(
    "nss",
    Usage::FILESYSTEM,
    probe_netware,
    &[Magic::new(b"SPB5", 4, 0)],
);
