use super::prelude::*;

const TUXONICE_MAGIC: &[u8] = b"\xed\xc3\x02\xe9\x98\x56\xe5\x0c";
/// The smallest that `mkswap` makes
const MIN_SIZE: u64 = 10 * 4096;

/// These are at the end of the first page, whose size is not known.
macro_rules! at_end_of_page {
    ([$($first:expr,)*] $($magic:literal,)*) => {
        &[
            $($first,)*
            $(Magic::new($magic, 0, 0x1000 - 10),)*
            $(Magic::new($magic, 0, 0x2000 - 10),)*
            $(Magic::new($magic, 0, 0x4000 - 10),)*
            $(Magic::new($magic, 0, 0x8000 - 10),)*
            $(Magic::new($magic, 0, 0x10000 - 10),)*
        ]
    };
}

fn set_info(pr: &mut Probe<'_>, mag: &Magic, version: &'static str) -> Result<bool> {
    let Some(header) = pr.buffer(1024, 516)? else {
        return Ok(false);
    };
    if version == "1" {
        let endianness = match (header.le32(0), header.be32(0)) {
            (1, _) => Endianness::Little,
            (_, 1) => Endianness::Big,
            _ => return Ok(false),
        };
        let last_page = match endianness {
            Endianness::Little => header.le32(4),
            Endianness::Big => header.be32(4),
        };
        if last_page == 0 {
            return Ok(false);
        }
        let page_size = mag.sboff as u32 + mag.magic.len() as u32;
        pr.set_fsendianness(&endianness);
        pr.set_fsblocksize(page_size);
        pr.set_fssize(u64::from(page_size) * u64::from(last_page));
        pr.set_fslastblock(last_page.wrapping_add(1).into());
    }
    // Older versions have something else there.
    let (_, padding) = header.split_at(172);
    if padding[..8].iter().all(|b| *b == 0) {
        pr.set_label_if_any(&header[28..44]);
        pr.set_uuid(&header.bytes(12));
    }
    pr.set_version(version);
    Ok(true)
}

fn probe_swap(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    // TuxOnIce keeps the signature while there is a hibernation image.
    if pr
        .buffer(0, TUXONICE_MAGIC.len() as u64)?
        .is_none_or(|b| *b == *TUXONICE_MAGIC)
    {
        return Ok(false);
    }
    if mag.magic == b"SWAP-SPACE" {
        pr.set_version("0");
        return Ok(true);
    }
    set_info(pr, mag, "1")
}

fn probe_swsuspend(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let version = match mag.magic {
        b"S1SUSPEND" => "s1suspend",
        b"S2SUSPEND" => "s2suspend",
        b"ULSUSPEND" => "ulsuspend",
        b"LINHIB0001" => "linhib0001",
        _ => "tuxonice",
    };
    set_info(pr, mag, version)
}

pub(super) static SWAP: IdInfo = IdInfo::new(
    "swap",
    Usage::OTHER,
    probe_swap,
    at_end_of_page!([] b"SWAP-SPACE", b"SWAPSPACE2",),
)
.min_size(MIN_SIZE);
pub(super) static SWSUSPEND: IdInfo = IdInfo::new(
    "swsuspend",
    Usage::OTHER,
    probe_swsuspend,
    at_end_of_page!([Magic::new(TUXONICE_MAGIC, 0, 0),] b"S1SUSPEND", b"S2SUSPEND", b"ULSUSPEND", b"LINHIB0001",),
)
.min_size(MIN_SIZE);
