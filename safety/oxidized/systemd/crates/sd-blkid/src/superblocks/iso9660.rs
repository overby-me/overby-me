use super::prelude::*;
use crate::bytes::is_space;
use crate::probe::Bytes;

const SECTOR_SIZE: u64 = 0x800;
const SUPERBLOCK_OFFSET: u64 = 0x8000;
const DESCRIPTOR_SIZE: u64 = 882;
const MAX_DESCRIPTORS: u64 = 16;

const BOOT_RECORD: u8 = 0;
const PRIMARY: u8 = 1;
const SUPPLEMENTARY: u8 = 2;
const END: u8 = 0xff;

/// Where the fields are that ISO 9660 and High Sierra have in different places.
struct Layout {
    root_dir_record: usize,
    volume_set_id: usize,
    publisher_id: usize,
    data_preparer_id: usize,
    application_id: usize,
    created: usize,
    modified: usize,
}

const ISO: Layout = Layout {
    root_dir_record: 156,
    volume_set_id: 190,
    publisher_id: 318,
    data_preparer_id: 446,
    application_id: 574,
    created: 813,
    modified: 830,
};
const HIGH_SIERRA: Layout = Layout {
    root_dir_record: 172,
    volume_set_id: 206,
    publisher_id: 334,
    data_preparer_id: 462,
    application_id: 590,
    created: 782,
    modified: 798,
};

/// Merges the same text from both descriptors: the one in ASCII has more characters, the one of Joliet has them all, and what they
/// cannot say is `_`. `None` if it is not the same text.
fn merge_utf16be_ascii(utf16: &[u8], ascii: &[u8]) -> Option<Vec<u8>> {
    let len = ascii.len();
    let max = 128 * 5 / 2;
    let mut out = Vec::with_capacity(max);
    let (mut a, mut u) = (0, 0);
    while u + 1 < len && a < len && out.len() + 1 < max {
        let is_pair =
            matches!(utf16[u], 0xd8..=0xdb) && u + 3 < len && matches!(utf16[u + 2], 0xdc..=0xdf);
        if is_pair {
            out.extend_from_slice(&utf16[u..u + 2]);
            u += 2;
        }
        let (unit, c) = ([utf16[u], utf16[u + 1]], ascii[a]);
        let merged = if c == b'_' {
            unit
        } else if unit == [0, b'_'] {
            [0, c]
        } else if unit[0] == 0 && c.eq_ignore_ascii_case(&unit[1]) {
            [0, if c.is_ascii_uppercase() { unit[1] } else { c }]
        } else {
            return None;
        };
        out.extend_from_slice(&merged);
        a += 1;
        u += 2;
    }
    while a < len && out.len() + 1 < max {
        out.extend_from_slice(&[0, ascii[a]]);
        a += 1;
    }
    Some(out).filter(|out| !out.is_empty())
}

fn is_ascii_empty(text: &[u8]) -> bool {
    matches!(text[0], 0 | b'_') || text.iter().all(|b| is_space(*b))
}

fn is_utf16be_empty(text: &[u8]) -> bool {
    let units = text.as_chunks::<2>().0;
    text.starts_with(b"\0_") || units.iter().all(|u| u[0] == 0 && is_space(u[1]))
}

/// With what both descriptors say about it.
fn set_id(pr: &mut Probe<'_>, name: &'static str, joliet: Option<&[u8]>, ascii: &[u8]) {
    match joliet {
        Some(utf16) => match merge_utf16be_ascii(utf16, ascii) {
            Some(merged) => pr.set_utf8_id_label(name, &merged, Encoding::Utf16Be),
            None => pr.set_utf8_id_label(name, utf16, Encoding::Utf16Be),
        },
        None => pr.set_id_label(name, ascii),
    }
}

/// The same for fields that programs fill with something that says that they are empty.
fn set_id_unless_empty(
    pr: &mut Probe<'_>,
    name: &'static str,
    joliet: Option<&[u8]>,
    ascii: &[u8],
) {
    match joliet.filter(|utf16| !is_utf16be_empty(utf16)) {
        Some(utf16) if is_ascii_empty(ascii) => {
            pr.set_utf8_id_label(name, utf16, Encoding::Utf16Be);
        }
        None if is_ascii_empty(ascii) => {}
        joliet => set_id(pr, name, joliet, ascii),
    }
}

/// From a date of 16 digits, and an offset in hours. Returns whether there is one.
fn set_uuid(pr: &mut Probe<'_>, date: &[u8], offset: u8) -> bool {
    if date.iter().all(|b| *b == b'0') && offset == 0 {
        return false;
    }
    let mut text = date[..4].to_vec();
    for digits in date[4..].as_chunks::<2>().0 {
        text.push(b'-');
        text.extend_from_slice(digits);
    }
    pr.set_formatted_uuid(date, text);
    true
}

#[derive(Default)]
struct Descriptors {
    boot: Option<Bytes>,
    primary: Option<Bytes>,
    joliet: Option<Bytes>,
}

fn read_descriptors(pr: &mut Probe<'_>, session: u64, high_sierra: bool) -> Result<Descriptors> {
    let mut d = Descriptors::default();
    for i in 0..MAX_DESCRIPTORS {
        if d.boot.is_some() && d.primary.is_some() && (high_sierra || d.joliet.is_some()) {
            break;
        }
        let off = session
            .wrapping_add(SUPERBLOCK_OFFSET)
            .wrapping_add(i * SECTOR_SIZE);
        let at = if high_sierra { 8 } else { 0 };
        let desc = match pr.buffer(off.wrapping_add(at), DESCRIPTOR_SIZE) {
            Ok(Some(desc)) => desc,
            Err(e) if d.primary.is_none() => return Err(e),
            _ => break,
        };
        let is_joliet = matches!(&desc[88..91], b"%/@" | b"%/C" | b"%/E");
        match desc[0] {
            END => break,
            BOOT_RECORD if d.boot.is_none() => d.boot = Some(desc),
            PRIMARY if d.primary.is_none() => d.primary = Some(desc),
            SUPPLEMENTARY if !high_sierra && d.joliet.is_none() && is_joliet => {
                d.joliet = Some(desc);
            }
            _ => {}
        }
    }
    Ok(d)
}

/// Whether the root directory begins with an entry for itself.
fn has_root_directory(pr: &mut Probe<'_>, record: &[u8], block_size: u16) -> Result<bool> {
    let (location, len) = (record.le32(2), record.le32(10));
    if len < 34 {
        return Ok(false);
    }
    let off = u64::from(location) * u64::from(block_size);
    let Some(root) = pr.buffer(off, len.min(2048).into())? else {
        return Ok(false);
    };
    let (entry_len, name_len, name) = (root[0], root[32], root[33]);
    Ok(entry_len >= 34 && name_len == 1 && name == 0 && root.le32(2) == location)
}

fn probe_iso9660(pr: &mut Probe<'_>, mag: &Magic) -> Result<bool> {
    let session = pr.hint("session_offset").unwrap_or(0);
    if !session.is_multiple_of(SECTOR_SIZE) {
        return Ok(false);
    }
    let high_sierra = mag.magic == b"CDROM";
    let d = read_descriptors(pr, session, high_sierra)?;
    let Some(pvd) = d.primary else {
        return Ok(false);
    };
    let layout = if high_sierra { HIGH_SIERRA } else { ISO };
    let block_size = pvd.le16(128);
    if block_size == 0 || !has_root_directory(pr, &pvd[layout.root_dir_record..], block_size)? {
        return Ok(false);
    }

    pr.set_fsblocksize(block_size.into());
    pr.set_block_size(block_size.into());
    pr.set_fssize(u64::from(pvd.le32(80)) * u64::from(block_size));

    let joliet = d.joliet.as_deref();
    let field = |at: usize, len: usize| (joliet.map(|j| &j[at..at + len]), &pvd[at..at + len]);
    let (utf16, ascii) = field(8, 32);
    set_id(pr, "SYSTEM_ID", utf16, ascii);
    let (utf16, ascii) = field(layout.volume_set_id, 128);
    set_id(pr, "VOLUME_SET_ID", utf16, ascii);
    for (name, at) in [
        ("PUBLISHER_ID", layout.publisher_id),
        ("DATA_PREPARER_ID", layout.data_preparer_id),
        ("APPLICATION_ID", layout.application_id),
    ] {
        let (utf16, ascii) = field(at, 128);
        set_id_unless_empty(pr, name, utf16, ascii);
    }

    for at in [layout.modified, layout.created] {
        let offset = if high_sierra { 0 } else { pvd[at + 16] };
        if set_uuid(pr, &pvd[at..at + 16], offset) {
            break;
        }
    }
    if let Some(boot) = &d.boot {
        pr.set_id_label("BOOT_SYSTEM_ID", &boot[7..39]);
    }
    if joliet.is_some() {
        pr.set_version("Joliet Extension");
    } else if high_sierra {
        pr.set_version("High Sierra");
    }
    let (utf16, ascii) = field(40, 32);
    match utf16 {
        Some(utf16) => match merge_utf16be_ascii(utf16, ascii) {
            Some(merged) => pr.set_utf8_label(&merged, Encoding::Utf16Be),
            None => pr.set_utf8_label(utf16, Encoding::Utf16Be),
        },
        None => pr.set_label(ascii),
    }
    Ok(true)
}

const fn at_session(magic: &'static [u8], sboff: u64) -> Magic {
    let mut mag = Magic::new(magic, 32, sboff);
    mag.offset_hint = Some("session_offset");
    mag
}

pub(super) static ISO9660: IdInfo = IdInfo::new(
    "iso9660",
    Usage::FILESYSTEM,
    probe_iso9660,
    &[at_session(b"CD001", 1), at_session(b"CDROM", 9)],
)
.tolerant();
