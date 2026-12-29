use super::prelude::*;

fn probe_drbdproxy_datalog(pr: &mut Probe<'_>, _: &Magic) -> Result<bool> {
    let Some(header) = pr.buffer(0, 40)? else {
        return Ok(false);
    };
    pr.set_uuid(&header.bytes(16));
    pr.set_version(format!("v{}", header.le64(8)));
    Ok(true)
}

pub(super) static DRBDPROXY_DATALOG: IdInfo = IdInfo::new(
    "drbdproxy_datalog",
    Usage::FILESYSTEM,
    probe_drbdproxy_datalog,
    &[Magic::new(b"DRBDdlh*", 0, 0)],
)
.min_size(16 * 1024);
