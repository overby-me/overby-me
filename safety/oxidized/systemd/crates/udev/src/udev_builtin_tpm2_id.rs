//! `src/udev/udev-builtin-tpm2_id.c`. The TPM is asked directly, not with the help of the tpm2-tss libraries.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};

use sd_basic::errno::errno_of;
use sd_basic::{Errno, Result};
use sd_device::{
    log_device_debug_errno, log_device_error, log_device_error_errno, log_device_warning_errno,
};

use crate::udev_builtin::{UdevBuiltin, udev_builtin_add_property};
use crate::udev_event::UdevEvent;

const TPM2_ST_NO_SESSIONS: u16 = 0x8001;
const TPM2_CC_GET_CAPABILITY: u32 = 0x17a;
const TPM2_CAP_TPM_PROPERTIES: u32 = 6;
const TPM2_PT_FAMILY_INDICATOR: u32 = 0x100;
const TPM2_PT_FIRMWARE_VERSION_2: u32 = 0x10c;

/// The values of the properties from `TPM2_PT_FAMILY_INDICATOR` to `TPM2_PT_FIRMWARE_VERSION_2`.
type Properties = [u32; (TPM2_PT_FIRMWARE_VERSION_2 - TPM2_PT_FAMILY_INDICATOR + 1) as usize];

#[derive(Debug, PartialEq, Eq)]
struct Tpm2VendorInfo {
    family_indicator: String,
    manufacturer: String,
    vendor_string: String,
    properties: Properties,
}

/// Characters that are packed into numbers, without the padding, and with `_` for what is not printable.
fn vendor_chars(values: &[u32]) -> String {
    let mut bytes: Vec<u8> = values.iter().flat_map(|v| v.to_be_bytes()).collect();
    bytes.truncate(
        bytes
            .iter()
            .rposition(|b| !matches!(b, b' ' | 0))
            .map_or(0, |i| i + 1),
    );
    bytes
        .iter()
        .map(|b| {
            if (b'!'..127).contains(b) {
                char::from(*b)
            } else {
                '_'
            }
        })
        .collect()
}

fn get_capability_command() -> Vec<u8> {
    let count = size_of::<Properties>() as u32 / 4;
    let mut c = TPM2_ST_NO_SESSIONS.to_be_bytes().to_vec();
    for v in [
        22,
        TPM2_CC_GET_CAPABILITY,
        TPM2_CAP_TPM_PROPERTIES,
        TPM2_PT_FAMILY_INDICATOR,
        count,
    ] {
        c.extend(v.to_be_bytes());
    }
    c
}

fn parse_response(response: &[u8]) -> Result<Tpm2VendorInfo> {
    let number = |at: usize| -> Result<u32> {
        let bytes = response.get(at..).and_then(<[u8]>::first_chunk);
        Ok(u32::from_be_bytes(*bytes.ok_or(Errno::EBADMSG)?))
    };
    // The header has the tag, the size and the response code.
    if number(6)? != 0 {
        return Err(Errno::ENOTRECOVERABLE);
    }
    // Then comes whether there is more, and what kind of capability this is.
    if number(11)? != TPM2_CAP_TPM_PROPERTIES {
        return Err(Errno::EBADMSG);
    }
    let mut properties = Properties::default();
    for i in 0..number(15)? as usize {
        let (property, value) = (number(19 + i * 8)?, number(23 + i * 8)?);
        let slot = property
            .checked_sub(TPM2_PT_FAMILY_INDICATOR)
            .and_then(|p| properties.get_mut(p as usize));
        if let Some(slot) = slot {
            *slot = value;
        }
    }
    Ok(Tpm2VendorInfo {
        family_indicator: vendor_chars(&properties[..1]),
        manufacturer: vendor_chars(&properties[5..6]),
        vendor_string: vendor_chars(&properties[6..10]),
        properties,
    })
}

fn tpm2_get_vendor_info(f: &mut File) -> Result<Tpm2VendorInfo> {
    f.write_all(&get_capability_command())
        .map_err(|e| errno_of(&e))?;
    let mut response = [0; 4096];
    let n = f.read(&mut response).map_err(|e| errno_of(&e))?;
    parse_response(&response[..n])
}

/// Like the modalias of a device, for the hardware database.
fn tpm2_vendor_info_to_modalias(info: &Tpm2VendorInfo) -> String {
    let [
        _,
        level,
        revision,
        day,
        year,
        _,
        _,
        _,
        _,
        _,
        tpm_type,
        fw1,
        fw2,
    ] = info.properties;
    format!(
        "fi{}:lv{level}:rv{}.{}:sy{year}:sd{day}:mf{}:vs{}:ty{tpm_type:x}:fw{}.{}.{fw2}:",
        info.family_indicator,
        revision / 100,
        revision % 100,
        info.manufacturer,
        info.vendor_string,
        fw1 >> 16,
        fw1 & 0xffff
    )
}

fn builtin_tpm2_id(event: &mut UdevEvent, argv: &[String]) -> Result {
    let dev = event.dev.clone();
    if argv.len() != 2 || argv[1] != "identify" {
        log_device_error!(&dev, "{}: expected: identify", argv[0]);
        return Err(Errno::EINVAL);
    }
    let dn = dev
        .devname()
        .map_err(|e| log_device_error_errno!(&dev, e, "Failed to get device node for device"))?;
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&dn)
        .map_err(|e| {
            log_device_debug_errno!(&dev, errno_of(&e), "Failed to initialize TCTI context");
            // What tpm2-tss makes of any error.
            log_device_error_errno!(
                &dev,
                Errno::ENOTRECOVERABLE,
                "Failed to open device node '{dn}'"
            )
        })?;
    let info = tpm2_get_vendor_info(&mut f).map_err(|e| {
        log_device_error_errno!(&dev, e, "Failed to acquire TPM2 vendor information")
    })?;

    let modalias = tpm2_vendor_info_to_modalias(&info);
    for (key, value) in [
        ("ID_TPM2_MANUFACTURER", &info.manufacturer),
        ("ID_TPM2_VENDOR_STRING", &info.vendor_string),
        ("ID_TPM2_MODALIAS", &modalias),
    ] {
        if !value.is_empty()
            && let Err(e) = udev_builtin_add_property(event, key, Some(value))
        {
            log_device_warning_errno!(&dev, e, "Failed to set {key} property, ignoring");
        }
    }
    Ok(())
}

pub const UDEV_BUILTIN_TPM2_ID: UdevBuiltin = UdevBuiltin {
    name: "tpm2_id",
    cmd: builtin_tpm2_id,
    help: "Identify TPM2 chips",
    init: None,
    exit: None,
    should_reload: None,
    run_once: true,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifies_a_software_tpm() {
        let values: [u32; 13] = [
            u32::from_be_bytes(*b"2.0\0"),
            0,
            183,
            76,
            2024,
            u32::from_be_bytes(*b"IBM\0"),
            u32::from_be_bytes(*b"SW  "),
            u32::from_be_bytes(*b" TPM"),
            0,
            0,
            1,
            0x2024_0125,
            0x0012_0000,
        ];
        let mut response = vec![
            0x80, 0x01, 0, 0, 0, 123, 0, 0, 0, 0, 1, 0, 0, 0, 6, 0, 0, 0, 13,
        ];
        for (i, v) in (0x100u32..).zip(values) {
            response.extend(i.to_be_bytes());
            response.extend(v.to_be_bytes());
        }
        let info = parse_response(&response).unwrap();
        assert_eq!(
            tpm2_vendor_info_to_modalias(&info),
            "fi2.0:lv0:rv1.83:sy2024:sd76:mfIBM:vsSW___TPM:ty1:fw8228.293.1179648:"
        );
        assert_eq!(parse_response(&response[..40]), Err(Errno::EBADMSG));
        assert_eq!(get_capability_command().len(), 22);
    }
}
