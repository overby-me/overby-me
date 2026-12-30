//! A new LUKS2 header: `_crypt_format_luks2()` of `lib/setup.c` and `lib/luks2/luks2_json_format.c`.

use std::rc::Rc;

use sd_basic::id128::{sd_id128_from_string, sd_id128_randomize};
use sd_basic::{Errno, Result, log_debug, log_error, log_notice};
use serde_json::json;

use super::Luks2;
use super::header::Header;
use super::keyslot::create_digest;
use super::metadata::{HEADER_SIZE_MAX, HEADER_SIZES, KEYSLOTS_SIZE_MAX, Metadata};
use crate::cipher;
use crate::device;
use crate::lock::Lock;
use crate::pbkdf::Pbkdf;
use sd_crypt::cipher::CipherSpec;
use sd_crypt::crypt::format_integrity;
use sd_crypt::device::{Device, SECTOR_SIZE};
use sd_crypt::integrity;

/// Of the header with its slots, unless somebody wants something else
const SIZE: u64 = 16 << 20;
const METADATA_SIZE: u64 = 16 << 10;
const INTEGRITY_KEY_MIN: u32 = 16;

/// What a volume is made of
#[derive(Clone)]
pub struct NewVolume<'a> {
    pub cipher: &'a str,
    pub cipher_mode: &'a str,
    pub key: &'a [u8],
    /// Without one it gets a random one.
    pub uuid: Option<&'a str>,
    pub label: &'a str,
    pub subsystem: &'a str,
    /// 0 for what suits the device
    pub sector_size: u32,
    /// `hmac(sha256)` for example. The key for it is the end of the volume key.
    pub integrity: Option<&'a str>,
    /// If the size of that key is not the usual one
    pub integrity_key_size: Option<u32>,
    /// Whether the header is on another device than the data, or could be
    pub detached: bool,
    /// Bytes, 0 for the default
    pub metadata_size: u64,
    pub keyslots_size: u64,
    /// In sectors, 0 for the default
    pub data_offset: u64,
    pub data_alignment: u64,
}

impl<'a> NewVolume<'a> {
    /// With everything else as it is by default
    pub fn new(cipher: &'a str, cipher_mode: &'a str, key: &'a [u8]) -> Self {
        Self {
            cipher,
            cipher_mode,
            key,
            uuid: None,
            label: "",
            subsystem: "",
            sector_size: 0,
            integrity: None,
            integrity_key_size: None,
            detached: false,
            metadata_size: 0,
            keyslots_size: 0,
            data_offset: 0,
            data_alignment: 0,
        }
    }
}

/// Where the parts of a new volume go, in bytes
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Layout {
    pub metadata: u64,
    pub keyslots: u64,
    pub data: u64,
}

/// `LUKS2_hdr_get_storage_params()`. The alignment of the data has an offset.
pub(super) fn layout(
    new: &NewVolume<'_>,
    (alignment, alignment_offset): (u64, u64),
    device: &Device,
) -> Result<Layout> {
    let metadata = match new.metadata_size {
        0 => METADATA_SIZE,
        size => size,
    };
    if !HEADER_SIZES.contains(&metadata)
        || !new.keyslots_size.is_multiple_of(4096)
        || new.keyslots_size > KEYSLOTS_SIZE_MAX
    {
        return Err(Errno::EINVAL);
    }
    let headers = 2 * metadata;
    let mut data = new
        .data_offset
        .checked_mul(SECTOR_SIZE)
        .ok_or(Errno::EINVAL)?;
    if data != 0 && data < headers {
        log_error!("Requested data offset is too small.");
        return Err(Errno::EINVAL);
    }
    let mut keyslots = match new.keyslots_size {
        0 => data.saturating_sub(headers) & !4095,
        size => size,
    };
    keyslots = keyslots.min(KEYSLOTS_SIZE_MAX);
    if keyslots == 0 {
        keyslots = SIZE - headers;
        // On a small device there is less room. A file grows.
        if let Ok(size) = device.size()
            && (headers..headers + keyslots).contains(&size)
            && !device::can_grow(device, headers + keyslots)
        {
            // As with libcryptsetup there is no header for a device that does not end with whole 4096 bytes.
            keyslots = size - headers;
        }
    }
    if data != 0 && headers + keyslots > data {
        keyslots = data - headers;
        log_debug!(
            "Decreasing keyslot area size to {keyslots} bytes due to the requested data offset {data} bytes."
        );
    }
    if data == 0 && alignment != 0 {
        data = (headers + keyslots).next_multiple_of(alignment) + alignment_offset;
    }
    if new.keyslots_size != 0 && new.keyslots_size != keyslots {
        log_notice!("WARNING: LUKS2 keyslots area size changed to {keyslots} bytes.");
    }
    Ok(Layout {
        metadata,
        keyslots,
        data,
    })
}

/// `LUKS2_check_encryption_sector()`
fn sector_size(new: &NewVolume<'_>, data: &Device, offset: u64) -> Result<u32> {
    // More than the device has does not matter for the remainder.
    let rest = data.size()?.wrapping_sub(offset);
    if new.sector_size == 0 {
        let best = device::best_sector_size(data);
        log_debug!(
            "Auto-detected optimal encryption sector size for device {} is {best} bytes.",
            data.path()
        );
        let fits = offset.is_multiple_of(best.into()) && rest.is_multiple_of(best.into());
        return Ok(if fits { best } else { 512 });
    }
    let size = new.sector_size;
    if !(512..=4096).contains(&size) || !size.is_power_of_two() {
        log_error!("Unsupported encryption sector size.");
        return Err(Errno::EINVAL);
    }
    if new.integrity.is_none() && !rest.is_multiple_of(size.into()) {
        log_error!("Device size is not aligned to requested sector size.");
        return Err(Errno::EINVAL);
    }
    Ok(size)
}

/// `LUKS2_check_encryption_params()`
fn check_cipher(device: &Rc<Device>, new: &NewVolume<'_>, spec: &CipherSpec) -> Result {
    let mut key_size = new.key.len();
    if let Some(kind) = new.integrity {
        if integrity::tag_size(Some(kind), new.cipher, new.cipher_mode) == 0 {
            return Err(Errno::EINVAL);
        }
        let size = integrity::key_size(kind, new.integrity_key_size)
            .ok()
            .filter(|s| (*s as usize) < key_size);
        let Some(size) = size else {
            log_error!("Volume key is too small for encryption with integrity extensions.");
            return Err(Errno::EINVAL);
        };
        if size == 0 {
            // The cipher makes the tags. Only the kernel can tell, and it does when the volume is activated.
            return Ok(());
        }
        if size < INTEGRITY_KEY_MIN {
            log_error!("Integrity key size is too small.");
            return Err(Errno::EINVAL);
        }
        key_size -= size as usize;
    }
    if new.cipher.eq_ignore_ascii_case("paes")
        || integrity::tag_size(None, new.cipher, new.cipher_mode) != 0
    {
        return Ok(());
    }
    cipher::check(device, spec, key_size)
}

/// `LUKS2_generate_hdr()`
fn metadata(
    new: &NewVolume<'_>,
    place: &Layout,
    sector_size: u32,
    pbkdf: &Pbkdf,
) -> Result<Metadata> {
    if place.keyslots < HEADER_SIZE_MAX - 2 * METADATA_SIZE {
        log_notice!(
            "WARNING: keyslots area ({} bytes) is very small, available LUKS2 keyslot count is very limited.",
            place.keyslots
        );
    }
    let mut m = Metadata::new(place.metadata, place.keyslots);
    let digest = create_digest(&mut m, new.key, pbkdf)?;
    m.assign(digest, "segments", 0, true)?;
    let encryption = if new.cipher_mode.is_empty() {
        new.cipher.to_owned()
    } else {
        format!("{}-{}", new.cipher, new.cipher_mode)
    };
    let mut segment = json!({
        "type": "crypt",
        "offset": place.data.to_string(),
        "size": "dynamic",
        "iv_tweak": "0",
        "encryption": encryption,
        "sector_size": sector_size,
    });
    if let Some(kind) = new.integrity {
        segment["integrity"] = json!({
            "type": kind,
            "journal_encryption": "none",
            "journal_integrity": "none",
        });
        if let Some(size) = new.integrity_key_size {
            segment["integrity"]["key_size"] = json!(size);
        }
    }
    m.insert("segments", 0, segment)?;
    Ok(m)
}

/// `LUKS2_wipe_header_areas()`: what was there before goes away, so that neither an old header nor old keys can be found. The area for slots
/// gets random data, so that one cannot see which of them are in use.
fn wipe(device: &Device, header: &Header) -> Result {
    let m = &header.metadata;
    let size = device.size()?;
    let max = 2 * HEADER_SIZE_MAX + KEYSLOTS_SIZE_MAX;
    let length = Some(m.data_offset()).filter(|o| (1..=max).contains(o));
    // A file does not grow by this.
    let length = length.unwrap_or(max).min(size);
    log_debug!("Wiping LUKS areas (0 - {length:#08x}) with zeroes.");
    device.zero(0, length)?;
    device::check_size(device, m.size(), true)?;
    let begin = 2 * header.size;
    log_debug!(
        "Wiping keyslots area ({begin:#08x} - {:#08x}) with random data.",
        m.size()
    );
    device::wipe_random(device, begin, m.keyslots_size())
}

impl Luks2 {
    /// Writes a new header, without slots. The key is not in it, only a digest.
    pub fn format(
        device: &Rc<Device>,
        data: &Rc<Device>,
        new: &NewVolume<'_>,
        pbkdf: &Pbkdf,
        locking: bool,
    ) -> Result<Self> {
        if device::is_zoned(device) {
            log_error!(
                "Zoned device {} cannot be used for LUKS header.",
                device.path()
            );
            return Err(Errno::EINVAL);
        }
        if new.data_alignment != 0 && !new.data_offset.is_multiple_of(new.data_alignment) {
            log_error!("Requested data alignment is not compatible with data offset.");
            return Err(Errno::EINVAL);
        }
        device::check_access(device)?;
        let none = |i: &&str| *i != "none";
        let mut new = NewVolume {
            integrity: new.integrity.filter(none),
            ..new.clone()
        };
        // With a header somewhere else the alignment is where the data begin.
        let alignment = if new.detached {
            if new.data_offset == 0 {
                new.data_offset = new.data_alignment;
            }
            (new.data_alignment * SECTOR_SIZE, 0)
        } else if new.data_alignment != 0 {
            (new.data_alignment * SECTOR_SIZE, 0)
        } else {
            device::alignment(data)
        };
        let spec = CipherSpec::new(new.cipher, new.cipher_mode);
        check_cipher(device, &new, &spec)?;
        let place = layout(&new, alignment, device)?;
        let sector_size = sector_size(&new, data, place.data)?;
        let uuid = match new.uuid {
            Some(u) if u.len() == 36 => sd_id128_from_string(u).map_err(|_e| {
                log_error!("Wrong LUKS UUID format provided.");
                Errno::EINVAL
            })?,
            Some(_) => {
                log_error!("Wrong LUKS UUID format provided.");
                return Err(Errno::EINVAL);
            }
            None => sd_id128_randomize(),
        };
        let metadata = metadata(&new, &place, sector_size, pbkdf)?;
        let mut header = Header::new(&uuid.to_uuid_string(), metadata)?;
        header.set_labels(new.label, new.subsystem)?;

        data.set_loop_block_size(sector_size);
        wipe(device, &header).inspect_err(|_e| {
            log_error!("Cannot wipe header on device {}.", device.path());
        })?;
        let mut volume = Self {
            header,
            device: Rc::clone(device),
            locking,
            serialize: false,
        };
        if volume.tag_size() != 0 {
            volume.format_tags(data, &spec)?;
        }
        let _lock = locking.then(|| Lock::write(device)).transpose()?;
        volume.header.write(device, true).map_err(|e| {
            let device = device.path();
            match e {
                Errno::EBUSY => log_error!("Cannot format device {device} in use."),
                Errno::EACCES => log_error!("Cannot format device {device}, permission denied."),
                _ => log_error!("Cannot format device {device}."),
            }
            if e == Errno::EACCES { Errno::EINVAL } else { e }
        })?;
        if data.size().is_ok_and(|s| s <= place.data) {
            log_notice!(
                "Device {} is too small for activation, there is no remaining space for data.",
                data.path()
            );
        }
        Ok(volume)
    }

    /// The superblock of dm-integrity, which keeps the tags
    fn format_tags(&self, data: &Device, spec: &CipherSpec) -> Result {
        let uuid = self.header.uuid();
        data.zero(self.metadata().data_offset(), 8 * SECTOR_SIZE)
            .and_then(|()| format_integrity(&self.mapping(spec, &uuid, false)?, data, None))
            .inspect_err(|_e| {
                log_error!("Cannot format integrity for device {}.", data.path());
            })
    }
}

#[cfg(test)]
#[path = "../tests/luks2_format.rs"]
mod tests;
