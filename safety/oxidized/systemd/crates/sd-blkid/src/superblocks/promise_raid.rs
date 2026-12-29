use super::prelude::*;

/// In sectors from the end.
const PLACES: [u64; 13] = [
    63, 255, 256, 16, 399, 591, 675, 735, 911, 974, 991, 951, 3087,
];

fn probe_pdcraid(pr: &mut Probe<'_>, _: &Magic) -> Result<bool> {
    if !pr.is_regular_file() && !pr.is_wholedisk() {
        return Ok(false);
    }
    let sectors = pr.size >> 9;
    for place in PLACES {
        let Some(sector) = sectors.checked_sub(place) else {
            return Ok(false);
        };
        let Some(signature) = pr.buffer(sector << 9, 24)? else {
            return Ok(false);
        };
        if *signature == *b"Promise Technology, Inc." {
            pr.set_magic(sector << 9, &signature);
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) static PROMISE_RAID: IdInfo = IdInfo::new(
    "promise_fasttrack_raid_member",
    Usage::RAID,
    probe_pdcraid,
    &[],
)
.min_size(0x40000);
