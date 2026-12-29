use super::prelude::*;

fn probe_bluestore(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    Ok(pr.superblock(mag, 22)?.is_some())
}

pub(super) static BLUESTORE: IdInfo = IdInfo::new(
    "ceph_bluestore",
    Usage::OTHER,
    probe_bluestore,
    &[Magic::new(b"bluestore block device", 0, 0)],
);
