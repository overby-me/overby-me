//! What a header has to be like, from `lib/luks2/luks2_json_metadata.c`, `luks2_keyslot.c`, `luks2_keyslot_luks2.c` and `luks2_keyslot_reenc.c`.
//!
//! The same rules hold for what is read and what is written, so that nothing is written that would be refused later. Where this is stricter,
//! it says so, and docs/DEVIATIONS.md too.

use serde_json::Value;

use super::metadata::{
    AF_STRIPES, BINARY, HEADER_SIZES, KEYSLOTS_MAX, KEYSLOTS_SIZE_MAX, Metadata, Requirements,
    Segment, af_size,
};
use crate::json::{
    self, Checked, Fault, Object, array, integer, integer_u32, object, string, string_u64,
};

/// The parts of a key derivation. Older versions of cryptsetup could leave those of another one behind.
fn kdf_fields(kind: &str) -> Option<&'static [&'static str]> {
    match kind {
        "pbkdf2" => Some(&["type", "salt", "hash", "iterations"]),
        "argon2i" | "argon2id" => Some(&["type", "salt", "time", "memory", "cpus"]),
        _ => None,
    }
}

/// `LUKS2_hdr_repair()`
pub fn repair(root: &mut Object) {
    let slots = root.get_mut("keyslots").and_then(Value::as_object_mut);
    for slot in slots.into_iter().flat_map(|s| s.values_mut()) {
        if slot.get("type").and_then(Value::as_str) != Some("luks2") {
            continue;
        }
        let Some(kdf) = slot.get_mut("kdf").and_then(Value::as_object_mut) else {
            continue;
        };
        let kind = kdf.get("type").and_then(Value::as_str);
        if let Some(fields) = kind.and_then(kdf_fields) {
            kdf.retain(|k, _| fields.contains(&k.as_str()));
        }
    }
}

/// Stricter: libcryptsetup takes any name that consists of digits, "01" and none at all as well, and then finds two for the same number.
fn named(kind: &str, name: &str) -> Checked<u32> {
    json::id(name).ok_or_else(|| {
        let what = format!("{kind} \"{name}\" is not in numbered form");
        if name.bytes().all(|b| b.is_ascii_digit()) {
            Fault::unsupported(what)
        } else {
            what.into()
        }
    })
}

/// All numbers in a list belong to objects that are there.
fn references(o: &Object, name: &str, to: &Object) -> Checked<()> {
    for v in array(o, name)? {
        let n = v
            .as_str()
            .ok_or_else(|| format!("\"{name}\" has more than strings in it"))?;
        object(to, n)?;
    }
    Ok(())
}

fn requirements(root: &Object) -> Checked<()> {
    let config = object(root, "config")?;
    if !config.contains_key("requirements") {
        return Ok(());
    }
    let names = json::strings(object(config, "requirements")?, "mandatory")?;
    let online = |n: &&&str| {
        let version = n.strip_prefix("online-reencrypt");
        version.is_some_and(|v| {
            let number = v.strip_prefix("-v").and_then(json::decimal);
            v.is_empty() || number.is_some()
        })
    };
    if names.unwrap_or_default().iter().filter(online).count() > 1 {
        return Err("there is more than one requirement for a reencryption".into());
    }
    Ok(())
}

/// What a token has to have, whatever plugin it is for: `LUKS2_token_validate()`.
pub fn token(root: &Object, token: &Object) -> Checked<()> {
    string(token, "type")?;
    references(token, "keyslots", object(root, "keyslots")?)
}

fn tokens(root: &Object) -> Checked<()> {
    for (name, t) in object(root, "tokens")? {
        named("token", name)?;
        let t = t.as_object().ok_or("a token is no object")?;
        token(root, t).map_err(|e| e.within(&format!("token {name}")))?;
    }
    Ok(())
}

fn digests(root: &Object) -> Checked<()> {
    for (name, d) in object(root, "digests")? {
        named("digest", name)?;
        let d = d.as_object().ok_or("a digest is no object")?;
        string(d, "type")
            .and_then(|_| references(d, "keyslots", object(root, "keyslots")?))
            .and_then(|()| references(d, "segments", object(root, "segments")?))
            .map_err(|e| e.within(&format!("digest {name}")))?;
    }
    Ok(())
}

fn crypt_segment(root: &Object, id: u32, o: &Object, size: u64) -> Checked<()> {
    string_u64(o, "iv_tweak")?;
    string(o, "encryption")?;
    let sector_size = integer_u32(o, "sector_size")?;
    if o.contains_key("integrity") {
        let i = object(o, "integrity")?;
        for name in ["type", "journal_encryption", "journal_integrity"] {
            string(i, name)?;
        }
        if i.contains_key("key_size") {
            // libcryptsetup takes for 0 what is no number.
            integer_u32(i, "key_size").map_err(|e| Fault::unsupported(e.to_string()))?;
        }
    }
    if sector_size == 0 || !sector_size.is_multiple_of(512) {
        return Err(format!("sectors of {sector_size} bytes do not exist").into());
    }
    if !size.is_multiple_of(sector_size.into()) {
        return Err("it does not end with a whole sector".into());
    }
    let digests = object(root, "digests")?;
    if !digests.values().any(|d| json::has(d.get("segments"), id)) {
        return Err("no digest is assigned to it".into());
    }
    Ok(())
}

fn segment(root: &Object, id: u32, o: &Object) -> Checked<()> {
    let kind = string(o, "type")?;
    let offset = string_u64(o, "offset")?;
    // "dynamic" for everything that there is
    let size = match string(o, "size")? {
        "dynamic" => 0,
        _ => string_u64(o, "size").and_then(|s| {
            if s == 0 {
                Err("it is empty".into())
            } else {
                Ok(s)
            }
        })?,
    };
    if !offset.is_multiple_of(512) || !size.is_multiple_of(512) {
        return Err("it does not consist of whole sectors".into());
    }
    json::strings(o, "flags")?;
    if kind == "crypt" {
        crypt_segment(root, id, o, size)?;
    }
    if kind.starts_with("hw-opal") {
        if size == 0 {
            return Err(format!("the type {kind} has to have a size").into());
        }
        integer(o, "opal_segment_number")?;
        integer(o, "opal_key_size")?;
        let range = string_u64(o, "opal_segment_size")?;
        if range == 0 || size > range {
            return Err("it is larger than the locking range".into());
        }
        if kind == "hw-opal-crypt" {
            crypt_segment(root, id, o, size)?;
        }
    }
    Ok(())
}

fn segments(root: &Object) -> Checked<()> {
    let all = object(root, "segments")?;
    let mut ids = Vec::new();
    for (name, s) in all {
        let id = named("segment", name)?;
        let s = s.as_object().ok_or("a segment is no object")?;
        segment(root, id, s).map_err(|e| e.within(&format!("segment {name}")))?;
        ids.push((id, Segment(s)));
    }
    ids.sort_by_key(|(id, _)| *id);
    // Those that describe another state come last, and nothing is missing in between.
    if ids.iter().zip(0..).any(|((id, _), i)| *id != i) {
        return Err("a segment is missing".into());
    }
    let regular = ids.iter().take_while(|(_, s)| !s.is_backup()).count();
    if regular == 0 || ids[regular..].iter().any(|(_, s)| !s.is_backup()) {
        return Err("there is no regular segment, or one behind the backup segments".into());
    }
    let (regular, backup) = ids.split_at(regular);
    for (i, (_, a)) in regular.iter().enumerate() {
        if a.size().is_none() && i + 1 != regular.len() {
            return Err("only the last regular segment can be as large as the device".into());
        }
        let end = |s: Segment<'_>| match s.size() {
            None => Ok(u64::MAX),
            Some(size) => {
                let end = s.offset().checked_add(size);
                end.ok_or(Fault::from("a segment ends nowhere"))
            }
        };
        for (_, b) in regular.iter().filter(|(id, _)| *id as usize != i) {
            if a.offset() >= b.offset() && a.offset() < end(*b)? {
                return Err("two segments overlap".into());
            }
        }
    }
    backup_segments(root, regular, backup)
}

/// While a volume is reencrypted, each segment is like the one from before or the one of after it.
fn backup_segments(
    root: &Object,
    regular: &[(u32, Segment<'_>)],
    backup: &[(u32, Segment<'_>)],
) -> Checked<()> {
    if !Requirements::of(root).contains(Requirements::ONLINE_REENCRYPT) {
        return Ok(());
    }
    let find = |flag| backup.iter().rfind(|(_, s)| s.has_flag(flag));
    let (Some((_, new)), Some((_, old))) = (find("backup-final"), find("backup-previous")) else {
        return Err("a backup segment is missing".into());
    };
    for (id, s) in regular {
        if !s.is_like(*new) && (s.has_flag("in-reencryption") || !s.is_like(*old)) {
            return Err(format!("segment {id} is neither like the old nor the new ones").into());
        }
    }
    Ok(())
}

/// Stricter: the numbers end where libcryptsetup stops to look at them, so that nothing is overwritten that it did not see.
fn keyslots(root: &Object) -> Checked<()> {
    for (name, k) in object(root, "keyslots")? {
        if named("key slot", name)? >= KEYSLOTS_MAX {
            return Err(Fault::unsupported(format!("there is no key slot {name}")));
        }
        let k = k.as_object().ok_or("a key slot is no object")?;
        string(k, "type")
            .and_then(|_| integer_u32(k, "key_size"))
            .map_err(|e| e.within(&format!("key slot {name}")))?;
    }
    Ok(())
}

fn config(root: &Object) -> Checked<()> {
    let config = object(root, "config")?;
    let metadata_size = string_u64(config, "json_size")?.checked_add(BINARY as u64);
    let Some(metadata_size) = metadata_size.filter(|s| HEADER_SIZES.contains(s)) else {
        return Err("the header has a size that does not exist".into());
    };
    let keyslots_size = string_u64(config, "keyslots_size")?;
    if !keyslots_size.is_multiple_of(4096) || keyslots_size > KEYSLOTS_SIZE_MAX {
        return Err("the area for key slots has a size that does not exist".into());
    }
    let segments = object(root, "segments")?
        .values()
        .filter_map(Value::as_object);
    let regular = segments.map(Segment).filter(|s| !s.is_backup());
    // 0 is for data on another device.
    let data = regular.map(Segment::offset).min().unwrap_or_default();
    if data != 0 && data < 2 * metadata_size + keyslots_size {
        return Err("the area for key slots reaches into the data".into());
    }
    json::strings(config, "flags").map(drop)
}

fn areas(root: &Object) -> Checked<()> {
    let config = object(root, "config")?;
    let begin = 2 * (string_u64(config, "json_size")? + BINARY as u64);
    let end = begin + string_u64(config, "keyslots_size")?;
    let mut areas = Vec::new();
    for (name, k) in object(root, "keyslots")? {
        let k = k.as_object().ok_or("a key slot is no object")?;
        let area = object(k, "area")?;
        string(area, "type")?;
        let (offset, size) = (string_u64(area, "offset")?, string_u64(area, "size")?);
        let area_end = offset.checked_add(size).filter(|e| *e <= end);
        let Some(area_end) = area_end.filter(|_| offset >= begin && size != 0) else {
            return Err(format!("the area of key slot {name} is somewhere else").into());
        };
        areas.push((offset, area_end, name));
    }
    areas.sort_unstable();
    match areas.windows(2).find(|a| a[1].0 < a[0].1) {
        Some(a) => Err(format!("the key slots {} and {} overlap", a[0].2, a[1].2).into()),
        None => Ok(()),
    }
}

/// `luks2_keyslot_validate()`, and stricter: C takes any number of stripes for the usual one, and reads what is behind an area that is too
/// small.
pub fn luks2_keyslot(k: &Object) -> Checked<()> {
    let kdf = object(k, "kdf")?;
    let kind = string(kdf, "type")?;
    if let Some(fields) = kdf_fields(kind) {
        if kdf.len() != fields.len() {
            return Err(format!("the key derivation has more in it than {kind} takes").into());
        }
        for name in fields {
            match *name {
                "type" | "salt" | "hash" => string(kdf, name).map(drop)?,
                name => integer(kdf, name).map(drop)?,
            }
        }
    }
    let af = object(k, "af")?;
    if string(af, "type")? != "luks1" {
        return Err("the splitter is not known".into());
    }
    string(af, "hash")?;
    if integer(af, "stripes")? != AF_STRIPES as i64 {
        return Err(Fault::unsupported(
            "the splitter does not have the usual number of stripes",
        ));
    }
    let area = object(k, "area")?;
    if string(area, "type")? != "raw" {
        return Err("the kind of the area is not known".into());
    }
    string(area, "encryption")?;
    integer(area, "key_size")?;
    if string_u64(area, "size")? < af_size(integer_u32(k, "key_size")?) {
        return Err(Fault::unsupported("the area is too small for the key"));
    }
    Ok(())
}

/// `reenc_keyslot_validate()`
fn reencrypt_keyslot(k: &Object) -> Checked<()> {
    if integer(k, "key_size")? != 1 {
        return Err("the size is not 1".into());
    }
    let area = object(k, "area")?;
    let kind = string(area, "type")?;
    if !matches!(string(k, "mode")?, "reencrypt" | "encrypt" | "decrypt") {
        return Err("the mode is not known".into());
    }
    if !matches!(string(k, "direction")?, "forward" | "backward") {
        return Err("the direction is not known".into());
    }
    if matches!(kind, "checksum" | "datashift-checksum") {
        string(area, "hash")?;
        let size = integer_u32(area, "sector_size")?;
        if size < 512 || !size.is_power_of_two() {
            return Err("sectors of this size do not exist".into());
        }
    }
    if matches!(
        kind,
        "datashift" | "datashift-checksum" | "datashift-journal"
    ) {
        let shift = string_u64(area, "shift_size")?;
        if shift == 0 || !shift.is_multiple_of(512) {
            return Err("the data cannot move by this much".into());
        }
    }
    Ok(())
}

/// `LUKS2_keyslots_validate()`
fn keyslot_contents(root: &Object) -> Checked<()> {
    let digests = object(root, "digests")?;
    let mut reencryptions = 0;
    for (name, k) in object(root, "keyslots")? {
        let id = named("key slot", name)?;
        let k = k.as_object().ok_or("a key slot is no object")?;
        match string(k, "type")? {
            "luks2" => {
                luks2_keyslot(k).map_err(|e| e.within(&format!("key slot {name}")))?;
                let digests = digests
                    .values()
                    .filter(|d| json::has(d.get("keyslots"), id));
                if digests.count() != 1 {
                    return Err(
                        format!("key slot {name} is not assigned to exactly 1 digest").into(),
                    );
                }
            }
            "reencrypt" => {
                reencrypt_keyslot(k).map_err(|e| e.within(&format!("key slot {name}")))?;
                reencryptions += 1;
            }
            _ => {}
        }
    }
    let known = Requirements::of(root).contains(Requirements::ONLINE_REENCRYPT);
    match reencryptions {
        0 if known => Err("the key slot of the reencryption is missing".into()),
        0 => Ok(()),
        1 if known || Requirements::has_online_reencryption(root) => Ok(()),
        1 => Err("the requirement for the reencryption is missing".into()),
        _ => Err("there is more than one key slot for a reencryption".into()),
    }
}

/// `LUKS2_hdr_validate()`. The size is that of one copy.
pub fn validate(m: &Metadata, header_size: u64) -> Checked<()> {
    let root = m.root();
    requirements(root)?;
    tokens(root)?;
    digests(root)?;
    segments(root)?;
    keyslots(root)?;
    config(root)?;
    areas(root)?;
    if m.metadata_size() != header_size {
        return Err("the size in the metadata is not that of the header".into());
    }
    if m.bytes().len() as u64 > header_size - BINARY as u64 {
        return Err("the metadata do not fit into the header".into());
    }
    keyslot_contents(root)
}

#[cfg(test)]
#[path = "../tests/luks2_validate.rs"]
pub(super) mod tests;
