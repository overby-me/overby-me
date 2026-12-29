//! `src/analyze/analyze-chid.c`

use std::fs::File;
use std::os::fd::{AsFd, BorrowedFd};

use sd_basic::ansi_color::{ansi_grey, ansi_highlight, ansi_normal};
use sd_basic::chid::{
    CHID_SMBIOS_TABLE, CHID_TYPES_MAX, ChidSmbiosField as F, ChidSmbiosFields, EXTRA_CHID_BASE,
    chid_calculate,
};
use sd_basic::edid::{edid_get_panel_id, edid_parse_blob};
use sd_basic::efi_api::efi_guid_to_id128;
use sd_basic::errno::errno_is_device_absent;
use sd_basic::escape::cescape;
use sd_basic::fileio::read_virtual_file_at;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::parse_util::{safe_atou, safe_atou8};
use sd_basic::utf8::{utf8_console_width, utf8_to_utf16, utf16_to_utf8};
use sd_basic::virt::{Virtualization, detect_container};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno_field, log_error, log_error_errno,
    log_error_errno_field, log_info, log_notice,
};
use sd_device::{Device, DeviceEnumerator, log_device_debug_errno};
use sd_shared::format_table::{Cell, CellData, Table};
use sd_shared::log_error_synthetic;

use crate::analyze::Args;

fn parse_chid_type(s: &str) -> Result<usize> {
    let (number, base, end) = match s.strip_prefix("ext") {
        Some(e) => (e, EXTRA_CHID_BASE, CHID_TYPES_MAX),
        None => (s, 0, EXTRA_CHID_BASE),
    };
    let t = (safe_atou(number)? as usize).saturating_add(base);
    if t < end { Ok(t) } else { Err(Errno::ERANGE) }
}

/// Its name in the legend, and the character that stands for it.
fn friendly(f: F) -> (&'static str, char) {
    match f {
        F::Manufacturer => ("manufacturer", 'M'),
        F::Family => ("family", 'F'),
        F::ProductName => ("product-name", 'P'),
        F::ProductSku => ("product-sku", 'S'),
        F::BaseboardManufacturer => ("baseboard-manufacturer", 'm'),
        F::BaseboardProduct => ("baseboard-product", 'p'),
        F::BiosVendor => ("bios-vendor", 'B'),
        F::BiosVersion => ("bios-version", 'v'),
        F::BiosMajor => ("bios-major", 'R'),
        F::BiosMinor => ("bios-minor", 'r'),
        F::EnclosureType => ("enclosure-type", 'e'),
        F::EdidPanel => ("edid-panel", 'E'),
    }
}

fn smbios_file(f: F) -> Option<&'static str> {
    Some(match f {
        F::Manufacturer => "sys_vendor",
        F::Family => "product_family",
        F::ProductName => "product_name",
        F::ProductSku => "product_sku",
        F::BaseboardManufacturer => "board_vendor",
        F::BaseboardProduct => "board_name",
        F::BiosVendor => "bios_vendor",
        F::BiosVersion => "bios_version",
        F::BiosMajor | F::BiosMinor => "bios_release",
        F::EnclosureType => "chassis_type",
        F::EdidPanel => return None,
    })
}

fn chid_smbios_fields_string(combination: u32) -> String {
    F::ALL
        .iter()
        .map(|f| {
            if combination & (1 << *f as u32) != 0 {
                friendly(*f).1
            } else {
                '-'
            }
        })
        .collect()
}

fn add_chid(table: &mut Table, guids: &[[u8; 16]; CHID_TYPES_MAX], t: usize) {
    let id = efi_guid_to_id128(guids[t]);
    if id.is_null() {
        return;
    }
    table.add_many([
        match t.checked_sub(EXTRA_CHID_BASE) {
            None => Cell::uint(t as u64),
            Some(extra) => Cell::string(format!("ext{extra}")),
        },
        Cell::string(chid_smbios_fields_string(CHID_SMBIOS_TABLE[t])),
        Cell::new(CellData::Uuid(id)),
    ]);
}

/// None if it is not set or empty, in which case the specification wants no ID that covers the field.
fn smbios_field_acquire(smbios_fd: BorrowedFd, f: F, file: &str) -> Result<Option<Vec<u8>>> {
    let mut buf = match read_virtual_file_at(smbios_fd, file, None) {
        Ok((buf, _)) => buf,
        Err(e @ Errno::ENOENT) => {
            log_debug_errno_field!(e, "SMBIOS field '{file}' not set, skipping.");
            return Ok(None);
        }
        Err(e) => return Err(log_error_errno!(e, "Failed to read SMBIOS field '{file}'")),
    };
    if buf.is_empty() || buf == b"\n" {
        log_debug!("SMBIOS field '{file}' is empty, skipping.");
        return Ok(None);
    }
    if buf.pop() != Some(b'\n') {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Expected SMBIOS field '{file}' to end in newline, but it doesn't, refusing."
        ));
    }

    let s = String::from_utf8_lossy(&buf);
    let converted = match f {
        // The kernel exports these as "major.minor" in decimal, while the ID wants two hexadecimal digits each.
        F::BiosMajor | F::BiosMinor => {
            let (major, minor) = s.split_once('.').ok_or_else(|| {
                log_error_synthetic!(
                    Errno::EINVAL,
                    "BIOS release field '{file}' contains no dot?"
                )
            })?;
            let p = if f == F::BiosMajor { major } else { minor };
            let u = safe_atou8(p).inspect_err(|e| {
                log_error_errno_field!(e, "Failed to parse BIOS release: {p}");
            })?;
            format!("{u:02x}")
        }
        // Decimal as well, but without padding, and zero is an empty string.
        F::EnclosureType => match safe_atou8(&s).inspect_err(|e| {
            log_error_errno_field!(e, "Failed to parse enclosure type: {s}");
        })? {
            0 => String::new(),
            u => format!("{u:x}"),
        },
        _ => return Ok(Some(buf)),
    };
    Ok(Some(converted.into_bytes()))
}

fn smbios_fields_acquire() -> Result<ChidSmbiosFields> {
    let smbios = File::open("/sys/class/dmi/id")
        .map_err(|e| log_error_errno!(e, "Failed to open SMBIOS sysfs object"))?;

    let mut fields = ChidSmbiosFields::default();
    for (f, field) in F::ALL.into_iter().zip(&mut fields) {
        if let Some(file) = smbios_file(f) {
            *field = smbios_field_acquire(smbios.as_fd(), f, file)?.map(utf8_to_utf16);
        }
    }
    Ok(fields)
}

fn edid_parse(drm_dev: &Device) -> Result<Vec<u16>> {
    let edid = drm_dev.sysattr_value_with_size("edid")?;
    if edid.is_empty() {
        return Err(Errno::ENXIO);
    }
    let panel = edid_parse_blob(&edid)
        .and_then(|header| edid_get_panel_id(&header))
        .ok()
        .ok_or(Errno::EBADMSG)?;
    Ok(utf8_to_utf16(panel))
}

/// The panel, if there is exactly one.
fn edid_search() -> Option<Vec<u16>> {
    let mut e = DeviceEnumerator::new();
    e.allow_uninitialized();
    e.add_match_subsystem("drm", true);

    let mut found = Vec::new();
    for d in e.devices() {
        match edid_parse(&d) {
            Ok(panel) => found.push((d.syspath(), panel)),
            Err(e) if errno_is_device_absent(e) => {}
            Err(e) => {
                log_device_debug_errno!(&d, e, "Failed to parse EDID from DRM device, skipping");
            }
        }
    }
    if found.len() > 1 {
        log_notice!("Multiple monitors detected, skipping EDID CHID extensions.");
        for (path, _) in found {
            log_info!("Hint: use --drm-device={path}");
        }
        return None;
    }
    let panel = found.pop().map(|(_, panel)| panel);
    if panel.is_none() {
        log_error!("No monitors detected, skipping EDID CHID extensions.");
    }
    panel
}

fn edid_of_device(path: &str) -> Result<Vec<u16>> {
    let drm_dev = Device::new_from_path(path)
        .map_err(|e| log_error_errno!(e, "Failed to open device {path}"))?;
    let is_drm = drm_dev
        .in_subsystem(&["drm"])
        .map_err(|e| log_error_errno!(e, "Failed to check if the device is a DRM device"))?;
    if !is_drm {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Cannot read EDID from a non-DRM device '{path}'"
        ));
    }
    edid_parse(&drm_dev).map_err(|e| log_error_errno!(e, "Failed to parse EDID for device {path}"))
}

fn print_legend(smbios_fields: &ChidSmbiosFields) {
    let (grey, normal) = (ansi_grey(), ansi_normal());
    let mut legend = format!("{grey}LEGEND: {normal}");
    let mut separator = false;
    let mut w = 0;
    for (f, field) in F::ALL.into_iter().zip(smbios_fields) {
        let value = field.as_ref().map(|field| {
            let bytes: Vec<u8> = field.iter().flat_map(|u| u.to_le_bytes()).collect();
            cescape(utf16_to_utf8(&bytes))
        });
        let color = if value.is_some() {
            ansi_highlight()
        } else {
            grey
        };
        let value = value.unwrap_or_else(|| "n/a".into());
        let (name, c) = friendly(f);
        let dots = if separator {
            format!(" {} ", glyph(Glyph::HorizontalDotted))
        } else {
            String::new()
        };
        legend += &format!(
            "{grey}{dots}{normal}{c}{grey} {} {normal}{name}{grey} ({color}{value}{grey}){normal}",
            glyph(Glyph::ArrowRight)
        );

        let width = |s: &str| utf8_console_width(s).unwrap_or(0);
        w += if separator { 3 } else { 0 } + 4 + width(name) + 2 + width(&value) + 1;
        separator = w <= 79;
        if !separator {
            legend += "\n        ";
            w = 8;
        }
    }
    println!("\n{legend}");
}

pub fn verb_chid(argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    if detect_container().is_ok_and(|v| v != Virtualization::None) {
        return Err(log_error_synthetic!(
            Errno::ENOTRECOVERABLE,
            "Container environments do not have SMBIOS."
        ));
    }

    let mut table = Table::new(&["type", "input", "chid"]);
    table.set_align_percent(0, 100);
    table.set_align_percent(1, 50);

    let mut smbios_fields = smbios_fields_acquire()?;
    smbios_fields[F::EdidPanel as usize] = match &args.drm_device_path {
        Some(path) => Some(edid_of_device(path)?),
        None => edid_search(),
    };

    let chids = chid_calculate(&smbios_fields);
    if argv.len() <= 1 {
        for t in 0..CHID_TYPES_MAX {
            add_chid(&mut table, &chids, t);
        }
    } else {
        for s in &argv[1..] {
            let t = parse_chid_type(s).inspect_err(|e| {
                log_error_errno_field!(e, "Failed to parse CHID type: {s}");
            })?;
            add_chid(&mut table, &chids, t);
        }
        table.set_sort(&[0]);
    }
    table.print_with_pager(args.json_format_flags, args.pager_flags, args.legend)?;

    if !args.json_format_flags.enabled() {
        print_legend(&smbios_fields);
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chid_types() {
        assert_eq!(parse_chid_type("0"), Ok(0));
        assert_eq!(parse_chid_type("14"), Ok(14));
        assert_eq!(parse_chid_type("15"), Err(Errno::ERANGE));
        assert_eq!(parse_chid_type("ext0"), Ok(15));
        assert_eq!(parse_chid_type("ext2"), Ok(17));
        assert_eq!(parse_chid_type("ext3"), Err(Errno::ERANGE));
        assert_eq!(parse_chid_type("ext4294967295"), Err(Errno::ERANGE));
        assert_eq!(parse_chid_type("ext"), Err(Errno::EINVAL));
        assert_eq!(parse_chid_type("x"), Err(Errno::EINVAL));
    }

    #[test]
    fn fields_as_characters() {
        assert_eq!(
            chid_smbios_fields_string(CHID_SMBIOS_TABLE[0]),
            "MFPS--BvRr--"
        );
        assert_eq!(
            chid_smbios_fields_string(CHID_SMBIOS_TABLE[EXTRA_CHID_BASE]),
            "MFP--------E"
        );
    }
}
