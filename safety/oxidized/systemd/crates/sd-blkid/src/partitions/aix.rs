use super::prelude::*;

pub(super) const MAGIC: &[u8] = b"\xc9\xc2\xd4\xc1";

/// Nothing but its magic string is known of it.
fn probe_aix(
    _: &mut Probe<'_>,
    _: &'static Magic,
    list: Option<&mut PartitionList>,
) -> Result<bool> {
    if let Some(list) = list {
        list.add_table("aix", 0);
    }
    Ok(true)
}

pub(super) static AIX: IdInfo = IdInfo::new("aix", probe_aix, &[Magic::new(MAGIC, 0, 0)]);
