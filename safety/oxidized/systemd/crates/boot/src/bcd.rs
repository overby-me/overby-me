//! `src/boot/bcd.c`: the title of the Windows installation in its boot configuration.
//!
//! That is a registry hive, `HKEY_LOCAL_MACHINE\BCD00000000` on a running system. Two of its keys matter:
//!
//! - `\Objects\{bootmgr}\Elements\24000001` is the property "displayorder". Its value "Element" is a list of GUIDs (`REG_MULTI_SZ`: UTF-16,
//!   separated by NUL).
//! - `\Objects\{GUID}\Elements\12000004` is the property "description". Its value "Element" is a string (`REG_SZ`).
//!
//! {bootmgr} always is {9dea862c-5cdd-4e70-acc1-f32b344d4795}. If its list has more than one GUID there are several installations, and then there
//! is no title. `bcdedit.exe /v` shows all of this.

use alloc::vec::Vec;

use crate::efi_string::{CString16, strcaseeq, strncaseeq};

/// "regf"
const SIG_BASE_BLOCK: u32 = 1718052210;
/// "nk"
const SIG_KEY: u16 = 27502;
/// "lf"
const SIG_SUBKEY_FAST: u16 = 26220;
/// "vk"
const SIG_KEY_VALUE: u16 = 27510;

const REG_SZ: u32 = 1;
const REG_MULTI_SZ: u32 = 7;

const BASE_BLOCK_SIZE: usize = 4096;
/// Offsets are relative to the end of the base block, where cells begin with their size. Without that size they point to what we want.
const HIVE_CELL_OFFSET: usize = BASE_BLOCK_SIZE + 4;

const KEY_SIZE: usize = 76;
const SUBKEY_FAST_SIZE: usize = 4;
const KEY_VALUE_SIZE: usize = 20;

/// `len` bytes at `offset`, and as many more as `extra` says. None if they are not all in there.
fn cell(hive: &[u8], offset: u32, len: usize, extra: impl FnOnce(&[u8]) -> usize) -> Option<&[u8]> {
    let rest = hive.get(offset as usize..)?;
    let len = len.checked_add(extra(rest.get(..len)?))?;
    rest.get(..len)
}

fn u16_at(data: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([data[at], data[at + 1]])
}

fn u32_at(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]])
}

/// The key that `path` leads to among the subkeys at `offset`.
fn get_subkey<'a>(hive: &'a [u8], offset: u32, path: &[&[u8]]) -> Option<&'a [u8]> {
    let subkey = cell(hive, offset, SUBKEY_FAST_SIZE, |s| {
        if u16_at(s, 0) == SIG_SUBKEY_FAST {
            usize::from(u16_at(s, 2)) * 8
        } else {
            0
        }
    })?;
    if u16_at(subkey, 0) != SIG_SUBKEY_FAST {
        return None;
    }
    // The offset of a key and the first letters of its name
    subkey[SUBKEY_FAST_SIZE..]
        .as_chunks::<8>()
        .0
        .iter()
        .filter(|entry| strncaseeq(path[0], &entry[4..], 4))
        .find_map(|entry| get_key(hive, u32_at(entry, 0), path))
}

/// The key that `path` leads to, if the one at `offset` has the first name in it. An empty name fits every key: the root has another one in
/// each hive.
fn get_key<'a>(hive: &'a [u8], offset: u32, path: &[&[u8]]) -> Option<&'a [u8]> {
    let key = cell(hive, offset, KEY_SIZE, |k| {
        if u16_at(k, 0) == SIG_KEY {
            u16_at(k, 72).into()
        } else {
            0
        }
    })?;
    if u16_at(key, 0) != SIG_KEY {
        return None;
    }
    let (name, rest) = path.split_first()?;
    let key_name = &key[KEY_SIZE..];
    if !name.is_empty() && !(name.len() == key_name.len() && strcaseeq(name, key_name)) {
        return None;
    }
    if rest.is_empty() {
        Some(key)
    } else {
        get_subkey(hive, subkeys_offset(key), rest)
    }
}

fn subkeys_offset(key: &[u8]) -> u32 {
    u32_at(key, 28)
}

/// Something in a key
struct KeyValue<'a> {
    kind: u32,
    data: &'a [u8],
    /// Whether the data can be a string. Upstream only takes those that are aligned.
    aligned: bool,
}

/// Data of up to four bytes is stored differently and not found, no string is so short.
fn get_key_value<'a>(hive: &'a [u8], key: &[u8], name: &[u8]) -> Option<KeyValue<'a>> {
    let (n_key_values, offset) = (u32_at(key, 36) as usize, u32_at(key, 40));
    if n_key_values == 0 || !offset.is_multiple_of(4) {
        return None;
    }
    let list = cell(hive, offset, n_key_values.checked_mul(4)?, |_| 0)?;
    list.as_chunks::<4>().0.iter().find_map(|offset| {
        let kv = cell(hive, u32::from_le_bytes(*offset), KEY_VALUE_SIZE, |kv| {
            u16_at(kv, 2).into()
        })?;
        let data_size = u32_at(kv, 4);
        let kv_name = &kv[KEY_VALUE_SIZE..];
        if u16_at(kv, 0) != SIG_KEY_VALUE || data_size & 1 << 31 != 0 {
            return None;
        }
        let data = cell(hive, u32_at(kv, 8), data_size as usize, |_| 0)?;
        (name.len() == kv_name.len() && strcaseeq(name, kv_name)).then(|| KeyValue {
            kind: u32_at(kv, 12),
            data,
            aligned: u32_at(kv, 8).is_multiple_of(2),
        })
    })
}

/// None if this is no BCD, or there is not exactly one installation.
pub fn get_bcd_title(bcd: &[u8]) -> Option<CString16> {
    if bcd.len() <= HIVE_CELL_OFFSET {
        return None;
    }
    let (base, hive) = bcd.split_at(HIVE_CELL_OFFSET);
    // Primary and secondary sequence number, major and minor version, type
    let field = |at| u32_at(base, at);
    if field(0) != SIG_BASE_BLOCK
        || (field(20), field(24), field(28)) != (1, 3, 0)
        || field(4) != field(8)
    {
        return None;
    }

    let objects = subkeys_offset(get_key(hive, field(36), &[b"", b"Objects"])?);
    let displayorder = get_subkey(
        hive,
        objects,
        &[
            b"{9dea862c-5cdd-4e70-acc1-f32b344d4795}",
            b"Elements",
            b"24000001",
        ],
    )?;
    let order = get_key_value(hive, displayorder, b"Element")?;
    // One GUID with a NUL, and that of the list
    if order.kind != REG_MULTI_SZ || order.data.len() != (38 + 2) * 2 || !order.aligned {
        return None;
    }
    let guid = &units(order.data)[..38];
    // Names of keys are ASCII if they can be.
    let guid: Vec<u8> = guid
        .iter()
        .map(|c| {
            u8::try_from(*c)
                .ok()
                .filter(|c| c.is_ascii_hexdigit() || b"-{}".contains(c))
        })
        .collect::<Option<_>>()?;

    let default = get_subkey(hive, objects, &[&guid])?;
    let description = get_subkey(hive, subkeys_offset(default), &[b"Elements", b"12000004"])?;
    let title = get_key_value(hive, description, b"Element")?;
    if title.kind != REG_SZ || !title.data.len().is_multiple_of(2) || !title.aligned {
        return None;
    }
    // The last unit should be a NUL.
    let title = units(title.data);
    title.split_last().map(|(_, t)| CString16::from_units(t))
}

fn units(data: &[u8]) -> Vec<u16> {
    data.as_chunks::<2>()
        .0
        .iter()
        .map(|u| u16::from_le_bytes(*u))
        .collect()
}

#[cfg(test)]
#[path = "tests/bcd.rs"]
pub(crate) mod tests;
