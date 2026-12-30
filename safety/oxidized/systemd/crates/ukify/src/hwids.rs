//! Descriptions of hardware for the sections `.hwids` and `.efifw`, by which the stub finds the devicetree or the firmware that fits. Keep it
//! in sync with `chid.rs` and `efi_firmware.rs` of the crate `boot`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use sd_basic::json::{Map, Value};

use crate::error::{Error, Result};
use crate::json::{loads, object};
use crate::python::{self, repr};

/// The descriptor, the hardware ID, and where the name and the compatible string or the ID of the firmware are
const DEVICE_STRUCT_SIZE: usize = 4 + 16 + 4 + 4;
const DEVICE_TYPE_DEVICETREE: u32 = 1;
const DEVICE_TYPE_UEFI_FW: u32 = 2;

const FWHEADERMAGIC: u32 = 0xfeed_dead;
const EFIFW_HEADER_SIZE: u32 = 4 + 4 + 4 + 4;

/// Of a hardware ID in text
fn parse_uuid(s: &str) -> Result<[u8; 16]> {
    let hex = s.replace("urn:", "").replace("uuid:", "");
    let hex = hex.trim_matches(['{', '}']).replace('-', "");
    let number = (hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| u128::from_str_radix(&hex, 16).ok())
        .flatten()
        .ok_or_else(|| Error::value("badly formed hexadecimal UUID string"))?;
    Ok(number.to_be_bytes())
}

/// As EFI has it, with the first three parts in little-endian order
fn to_efi_guid(mut id: [u8; 16]) -> [u8; 16] {
    id[..4].reverse();
    id[4..6].reverse();
    id[6..8].reverse();
    id
}

/// All files `*.json` below a directory, links to other directories left out
fn find_json(dir: &Path, found: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_name().as_bytes().ends_with(b".json") {
            found.push(path.clone());
        }
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            find_json(&path, found);
        }
    }
}

struct Description {
    kind: u32,
    name: String,
    /// The compatible string of a devicetree, or the ID of firmware
    target: String,
    ids: Vec<[u8; 16]>,
}

fn string(value: Option<&Value>) -> Result<String> {
    value
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .ok_or_else(|| Error::other("TypeError", "a string was expected"))
}

fn parse_description(file: &Path, data: &Map) -> Result<Vec<Description>> {
    let name = file.display();
    for key in ["type", "name", "hwids"] {
        if !data.contains_key(key) {
            return Err(Error::value(format!(
                "hwid description file \"{name}\" does not contain \"{key}\""
            )));
        }
    }
    if !data.contains_key("compatible") && !data.contains_key("fwid") {
        return Err(Error::value(format!(
            "hwid description file \"{name}\" must contain one of compatible,fwid"
        )));
    }
    let kind = match string(data.get("type"))?.as_str() {
        "devicetree" => DEVICE_TYPE_DEVICETREE,
        "uefi-fw" => DEVICE_TYPE_UEFI_FW,
        other => return Err(Error::other("KeyError", repr(other))),
    };
    let mut descriptions = Vec::new();
    for (key, kind_of_key) in [
        ("compatible", DEVICE_TYPE_DEVICETREE),
        ("fwid", DEVICE_TYPE_UEFI_FW),
    ] {
        let Some(target) = data.get(key) else {
            continue;
        };
        if kind != kind_of_key {
            return Err(Error::value(format!(
                "wrong attribute \"{key}\" for hwid description file \"{name}\", device type: \"{kind}\""
            )));
        }
        let ids = data.get("hwids").and_then(Value::as_array);
        descriptions.push(Description {
            kind,
            name: string(data.get("name"))?,
            target: string(Some(target))?,
            ids: ids
                .into_iter()
                .flatten()
                .map(|id| parse_uuid(&string(Some(id))?))
                .collect::<Result<_>>()?,
        });
    }
    Ok(descriptions)
}

/// The section `.hwids`: a table of devices, one of zeros at its end, and the strings.
pub fn parse_hwid_dir(path: &Path) -> Result<Vec<u8>> {
    let mut files = Vec::new();
    find_json(path, &mut files);
    // By the parts of the path
    files.sort_by(|a, b| {
        let parts = |p: &'_ PathBuf| p.as_os_str().as_bytes().to_owned();
        parts(a)
            .split(|b| *b == b'/')
            .cmp(parts(b).split(|b| *b == b'/'))
    });

    let mut strings = BTreeSet::new();
    let mut devices: Map<(u32, String, String), BTreeSet<[u8; 16]>> = Map::new();
    for file in &files {
        let data = object(&loads(&python::read_text(file)?)?)?;
        for d in parse_description(file, &data)? {
            strings.extend([d.name.clone(), d.target.clone()]);
            devices
                .entry((d.kind, d.name, d.target))
                .or_default()
                .extend(d.ids);
        }
    }

    let count = 1 + devices.values().map(BTreeSet::len).sum::<usize>();
    let mut offsets = BTreeMap::new();
    let mut blob = Vec::new();
    for s in &strings {
        offsets.insert(s.as_str(), count * DEVICE_STRUCT_SIZE + blob.len());
        blob.extend_from_slice(s.as_bytes());
        blob.push(0);
    }
    let offset = |s: &str| {
        let offset = offsets.get(s).copied().unwrap_or_default();
        u32::try_from(offset).unwrap_or(u32::MAX).to_le_bytes()
    };

    let mut table = Vec::with_capacity(count * DEVICE_STRUCT_SIZE + blob.len());
    for ((kind, name, target), ids) in &devices {
        for id in ids {
            table.extend((DEVICE_STRUCT_SIZE as u32 | kind << 28).to_le_bytes());
            table.extend(to_efi_guid(*id));
            table.extend(offset(name));
            table.extend(offset(target));
        }
    }
    table.resize(table.len() + DEVICE_STRUCT_SIZE, 0);
    table.append(&mut blob);
    Ok(table)
}

/// A section `.efifw`: the only file in a directory whose name is the ID of the firmware.
pub fn parse_efifw_dir(path: &Path) -> Result<Vec<u8>> {
    if !path.is_dir() {
        return Err(Error::value(format!(
            "{} is not a directory or it does not exist",
            path.display()
        )));
    }
    let files: Vec<PathBuf> = fs::read_dir(path)
        .and_then(|d| d.map(|e| e.map(|e| e.path())).collect())
        .map_err(|e| Error::io(&e, path))?;
    let [file] = &files[..] else {
        return Err(Error::value(format!(
            "{} must contain exactly one firmware image file",
            path.display()
        )));
    };
    let payload = python::read_bytes(file)?;
    if payload.is_empty() {
        return Err(Error::value(format!(
            "{} is a zero byte file!",
            file.display()
        )));
    }

    let mut id = path
        .components()
        .next_back()
        .map_or_else(Vec::new, |c| c.as_os_str().as_bytes().to_owned());
    id.push(0);
    let size = |n: usize| {
        u32::try_from(n)
            .map(u32::to_le_bytes)
            .map_err(|_e| Error::other("struct.error", "the firmware is too large"))
    };
    let mut section = Vec::with_capacity(payload.len() + id.len() + 16);
    section.extend(FWHEADERMAGIC.to_le_bytes());
    section.extend(EFIFW_HEADER_SIZE.to_le_bytes());
    section.extend(size(id.len())?);
    section.extend(size(payload.len())?);
    section.extend(id);
    section.extend(payload);
    Ok(section)
}

#[cfg(test)]
#[path = "tests/hwids.rs"]
mod tests;
