use super::prelude::*;

const HEADER_SIZE: u64 = 512;
const LUKS_MAGIC: &[u8] = b"LUKS\xba\xbe";
const LUKS_MAGIC_2: &[u8] = b"SKUL\xba\xbe";
/// Where the second header of LUKS2 can be, for when the first one is damaged.
const SECONDARY_OFFSETS: [u64; 9] = [
    0x04000, 0x08000, 0x10000, 0x20000, 0x40000, 0x80000, 0x10_0000, 0x20_0000, 0x40_0000,
];

fn attributes(pr: &mut Probe<'_>, header: &[u8], offset: u64) {
    pr.set_magic(offset, &header[..6]);
    let version = header.be16(6);
    pr.set_version(version.to_string());
    if matches!(version, 1 | 2) {
        pr.set_text_uuid(&header[168..208]);
    }
    if version == 2 {
        pr.set_label(&header[24..72]);
        pr.set_id_label("SUBSYSTEM", &header[208..256]);
    }
}

fn is_valid(header: &[u8], magic: &[u8], offset: u64) -> bool {
    header.starts_with(magic) && (header.be16(6) != 2 || header.be64(256) == offset)
}

fn probe_luks(pr: &mut Probe<'_>, _: &Magic) -> Result<bool> {
    let Some(header) = pr.buffer(0, HEADER_SIZE)? else {
        return Ok(false);
    };
    if is_valid(&header, LUKS_MAGIC, 0) {
        attributes(pr, &header, 0);
        return Ok(true);
    }
    if !pr.safeprobe {
        for offset in SECONDARY_OFFSETS {
            let Some(header) = pr.buffer(offset, HEADER_SIZE)? else {
                return Ok(false);
            };
            if is_valid(&header, LUKS_MAGIC_2, offset) {
                attributes(pr, &header, offset);
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Of a drive that encrypts by itself and is locked nothing else can be read.
fn probe_luks_opal(pr: &mut Probe<'_>, _: &Magic) -> Result<bool> {
    let Some(header) = pr.buffer(0, HEADER_SIZE)? else {
        return Ok(false);
    };
    if !is_valid(&header, LUKS_MAGIC, 0)
        || header.be16(6) != 2
        || !header[208..].starts_with(b"HW-OPAL\0")
        || !pr.is_opal_locked()
    {
        return Ok(false);
    }
    attributes(pr, &header, 0);
    Ok(true)
}

pub(super) static LUKS: IdInfo = IdInfo::new("crypto_LUKS", Usage::CRYPTO, probe_luks, &[]);
pub(super) static LUKS_OPAL: IdInfo =
    IdInfo::new("crypto_LUKS", Usage::CRYPTO, probe_luks_opal, &[]);
