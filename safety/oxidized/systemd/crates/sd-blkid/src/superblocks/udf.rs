use super::prelude::*;
use crate::encode::to_utf8;

const TAG_PRIMARY_VOLUME: u16 = 1;
const TAG_ANCHOR: u16 = 2;
const TAG_IMPLEMENTATION_USE: u16 = 4;
const TAG_LOGICAL_VOLUME: u16 = 6;
const TAG_TERMINATING: u16 = 8;
const TAG_LOGICAL_VOLUME_INTEGRITY: u16 = 9;

/// The volume structure descriptors, that say what is on the disc, start there.
const STRUCTURE_OFFSET: u64 = 0x8000;
const DESCRIPTOR_SIZE: u64 = 440;
/// Every descriptor begins with a tag.
const TAG_SIZE: usize = 16;

/// A string with its encoding before and its length, which includes the encoding, behind it.
fn dstring(field: &[u8]) -> Option<(Encoding, &[u8])> {
    let [encoding, text @ .., len] = field else {
        return None;
    };
    let encoding = match encoding {
        8 => Encoding::Latin1,
        16 => Encoding::Utf16Be,
        _ => return None,
    };
    let len = usize::from(*len).saturating_sub(1).min(text.len());
    Some((encoding, &text[..len]))
}

/// The other character sets are of no use, since nobody says which it is.
fn is_charset_udf(charset: &[u8]) -> bool {
    charset[0] == 0 && until_nul(&charset[1..64]) == b"OSTA Compressed Unicode"
}

/// The first 16 characters of the ID of the volume set should be unique, and hexadecimal. If they are not, some of them are made so.
fn uuid_from_volume_set_id(field: &[u8]) -> Option<String> {
    let (encoding, text) = dstring(field)?;
    let text = to_utf8(encoding, text, 17);
    if text.len() < 8 {
        return None;
    }
    let mut buf = [0; 16];
    buf[..text.len()].copy_from_slice(&text);
    let hex_digits = buf.iter().take_while(|b| b.is_ascii_hexdigit()).count();
    let hex = |b: &[u8]| -> String { b.iter().map(|b| format!("{b:02x}")).collect() };
    let lower = |b: &[u8]| String::from_utf8_lossy(b).to_ascii_lowercase();
    Some(match hex_digits {
        0..8 => hex(&buf[..8]),
        8..16 => lower(&buf[..8]) + &hex(&buf[8..12]),
        _ => lower(&buf),
    })
}

fn is_structure_descriptor(id: &[u8]) -> bool {
    matches!(id, b"BEA01" | b"BOOT2" | b"CD001" | b"CDW02" | b"TEA01")
}

/// Whether there is a UDF descriptor in the sequence that starts at `STRUCTURE_OFFSET` of the session. `None` if it cannot be read.
fn has_udf_structure(pr: &mut Probe<'_>, session: u64, step: u64) -> Result<Option<bool>> {
    for i in 0..64 {
        let Some(vsd) = pr.buffer(session + STRUCTURE_OFFSET + i * step, 7)? else {
            return Ok(None);
        };
        match &vsd[1..6] {
            b"NSR02" | b"NSR03" => return Ok(Some(true)),
            id if is_structure_descriptor(id) => {}
            _ => break,
        }
    }
    Ok(Some(false))
}

/// Tries the sizes that a block can have, and returns the one for which there is an anchor, with where that points: the length and
/// the location of the volume descriptors.
fn find_anchor(pr: &mut Probe<'_>) -> Result<Option<(u32, u32, u32)>> {
    let session = pr.hint("session_offset").unwrap_or(0);
    let sector_size = pr.sector_size();
    let mut valid_2048 = None;
    let sizes = [512, 1024, 2048, 4096]
        .into_iter()
        .filter(|s| *s != sector_size);
    for block_size in std::iter::once(sector_size).chain(sizes) {
        let size = u64::from(block_size);
        if !session.is_multiple_of(size) || session > u64::MAX / 2 {
            continue;
        }
        // Smaller blocks have the same structure.
        let step = size.max(2048);
        let known = valid_2048.filter(|_| session == 0 && step == 2048);
        let has_structure = match known {
            Some(valid) => valid,
            None => match has_udf_structure(pr, session, step)? {
                Some(valid) => valid,
                None => return Ok(None),
            },
        };
        if session == 0 && step == 2048 {
            valid_2048 = Some(has_structure);
        }
        if !has_structure {
            continue;
        }
        for block in [256, 512] {
            let Some(vd) = pr.buffer(session + block * size, DESCRIPTOR_SIZE)? else {
                return Ok(None);
            };
            if u64::from(vd.le32(12)) == session / size + block && vd.le16(0) == TAG_ANCHOR {
                let anchor = &vd[TAG_SIZE..];
                return Ok(Some((block_size, anchor.le32(0), anchor.le32(4))));
            }
        }
    }
    Ok(None)
}

/// What has been found of the volume so far. The first descriptor of each kind that has something counts.
#[derive(Default)]
struct Volume {
    is_udf: bool,
    revision: u16,
    /// Length and location of the integrity sequence
    integrity: (u32, u32),
    label: bool,
    uuid: bool,
    logical_volume_id: bool,
    volume_id: bool,
    volume_set_id: bool,
    application_id: bool,
    publisher_id: bool,
}

impl Volume {
    fn is_complete(&self) -> bool {
        self.is_udf
            && self.volume_id
            && self.uuid
            && self.volume_set_id
            && self.logical_volume_id
            && self.label
            && self.has_integrity()
            && self.application_id
            && self.publisher_id
    }

    fn has_integrity(&self) -> bool {
        self.integrity.0 != 0 && self.integrity.1 != 0
    }

    /// Sets the value, and returns whether that is done now.
    fn set_id(pr: &mut Probe<'_>, done: bool, name: &'static str, field: &[u8]) -> bool {
        if !done && let Some((encoding, text)) = dstring(field) {
            pr.set_utf8_id_label(name, text, encoding);
            return true;
        }
        done
    }

    fn primary(&mut self, pr: &mut Probe<'_>, vd: &[u8]) {
        let volume_set_id = &vd[56..184];
        if is_charset_udf(&vd[184..248]) {
            self.volume_id = Self::set_id(pr, self.volume_id, "VOLUME_ID", &vd[8..40]);
            if !self.uuid
                && let Some(mut uuid) = uuid_from_volume_set_id(volume_set_id)
            {
                uuid.push('\0');
                self.uuid = pr.set_text_uuid(uuid.as_bytes());
            }
            let done = self.volume_set_id;
            self.volume_set_id = Self::set_id(pr, done, "VOLUME_SET_ID", volume_set_id);
        }
        if !self.application_id {
            let id = |field| {
                let id = until_nul(field);
                id.strip_prefix(b"*").unwrap_or(id)
            };
            let (application, implementation) = (id(&vd[329..352]), id(&vd[373..396]));
            let id = if application.is_empty() {
                implementation
            } else {
                application
            };
            if !id.is_empty() {
                pr.set_id_label("APPLICATION_ID", id);
                self.application_id = true;
            }
        }
    }

    fn logical(&mut self, pr: &mut Probe<'_>, vd: &[u8]) {
        let partition_maps = vd.le32(252);
        if !self.has_integrity() && partition_maps != 0 {
            self.integrity = (vd.le32(416), vd.le32(420));
        }
        if until_nul(&vd[201..224]) == b"*OSTA UDF Compliant" {
            self.is_udf = true;
            if self.revision == 0 {
                self.revision = vd.le16(224);
            }
        }
        let id = &vd[68..196];
        if is_charset_udf(&vd[4..68]) {
            if !self.label
                && let Some((encoding, text)) = dstring(id)
            {
                pr.set_utf8_label(text, encoding);
                self.label = true;
            }
            let done = self.logical_volume_id;
            self.logical_volume_id = Self::set_id(pr, done, "LOGICAL_VOLUME_ID", id);
        }
    }

    fn implementation_use(&mut self, pr: &mut Probe<'_>, vd: &[u8]) {
        if until_nul(&vd[5..28]) == b"*UDF LV Info" && is_charset_udf(&vd[36..100]) {
            self.publisher_id = Self::set_id(pr, self.publisher_id, "PUBLISHER_ID", &vd[228..264]);
        }
    }
}

/// A disc that is written to again may need a newer revision than it was made with. `None` if it cannot be read.
fn integrity_revision(pr: &mut Probe<'_>, off: u64, location: u32) -> Result<Option<u16>> {
    let Some(vd) = pr.buffer(off, DESCRIPTOR_SIZE)? else {
        return Ok(None);
    };
    let (partitions, use_len) = (vd.le32(TAG_SIZE + 56), vd.le32(TAG_SIZE + 60));
    if vd.le16(0) != TAG_LOGICAL_VOLUME_INTEGRITY || vd.le32(12) != location || use_len < 46 {
        return Ok(Some(0));
    }
    let implementation = off + TAG_SIZE as u64 + 64 + 8 * u64::from(partitions);
    let Some(info) = pr.buffer(implementation, 46)? else {
        return Ok(None);
    };
    let (read, write) = (info.le16(40), info.le16(42));
    Ok(Some(read.max(write)))
}

fn probe_udf(pr: &mut Probe<'_>, _: &Magic) -> Result<bool> {
    let Some((block_size, len, location)) = find_anchor(pr)? else {
        return Ok(false);
    };
    let mut volume = Volume::default();
    for i in 0..(len / block_size).min(64) {
        let off = (u64::from(location) + u64::from(i)) * u64::from(block_size);
        let Some(vd) = pr.buffer(off, DESCRIPTOR_SIZE)? else {
            return Ok(false);
        };
        let tag = vd.le16(0);
        if tag == 0 || vd.le32(12) != location.wrapping_add(i) {
            break;
        }
        let vd = &vd[TAG_SIZE..];
        match tag {
            TAG_TERMINATING => break,
            TAG_PRIMARY_VOLUME => volume.primary(pr, vd),
            TAG_LOGICAL_VOLUME => volume.logical(pr, vd),
            TAG_IMPLEMENTATION_USE => volume.implementation_use(pr, vd),
            _ => {}
        }
        if volume.is_complete() {
            break;
        }
    }
    if !volume.is_udf {
        return Ok(false);
    }
    let mut revision = volume.revision;
    let (len, location) = volume.integrity;
    if location != 0 && u64::from(len) >= DESCRIPTOR_SIZE {
        let off = u64::from(location) * u64::from(block_size);
        let Some(needed) = integrity_revision(pr, off, location)? else {
            return Ok(false);
        };
        revision = revision.max(needed);
    }
    if revision != 0 {
        pr.set_version(format!("{:x}.{:02x}", revision >> 8, revision & 0xff));
    }
    pr.set_fsblocksize(block_size);
    pr.set_block_size(block_size);
    Ok(true)
}

const fn at_session(magic: &'static [u8]) -> Magic {
    let mut mag = Magic::new(magic, 32, 1);
    mag.offset_hint = Some("session_offset");
    mag
}

pub(super) static UDF: IdInfo = IdInfo::new(
    "udf",
    Usage::FILESYSTEM,
    probe_udf,
    &[
        at_session(b"BEA01"),
        at_session(b"BOOT2"),
        at_session(b"CD001"),
        at_session(b"CDW02"),
        at_session(b"NSR02"),
        at_session(b"NSR03"),
        at_session(b"TEA01"),
    ],
)
.tolerant();
