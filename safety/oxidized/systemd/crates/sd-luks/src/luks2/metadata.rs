//! The metadata of LUKS2, from `lib/luks2/luks2_json_metadata.c`, `luks2_segment.c`, `luks2_digest.c` and `luks2_keyslot.c`.
//!
//! What was read stays as it is, with all that nobody here knows about, and so does its order.

use std::fmt;
use std::ops::{BitOr, BitOrAssign};

use sd_basic::{Errno, Result, log_debug, log_info};
use serde_json::{Value, json};

use super::validate;
use crate::json::{self, Checked, Object};
use sd_crypt::params::*;

/// Of the binary part of a header
pub const BINARY: usize = 4096;

/// What one copy can be large, with the binary part, which is also where the second one begins
pub const HEADER_SIZES: [u64; 9] = [
    0x4000, 0x8000, 0x1_0000, 0x2_0000, 0x4_0000, 0x8_0000, 0x10_0000, 0x20_0000, 0x40_0000,
];
pub const HEADER_SIZE_MAX: u64 = 0x40_0000;
pub const KEYSLOTS_SIZE_MAX: u64 = 0x800_0000;

pub const KEYSLOTS_MAX: u32 = 32;
pub const TOKENS_MAX: u32 = 32;
pub const DIGESTS_MAX: u32 = 8;

pub const AF_STRIPES: u32 = 4000;

/// Only used if somebody asks for this slot
pub const PRIORITY_IGNORE: i64 = 0;
pub const PRIORITY_NORMAL: i64 = 1;
pub const PRIORITY_PREFER: i64 = 2;

/// The persistent flags, with their names in the header
const FLAGS: [(u32, &str); 7] = [
    (CRYPT_ACTIVATE_ALLOW_DISCARDS, "allow-discards"),
    (CRYPT_ACTIVATE_SAME_CPU_CRYPT, "same-cpu-crypt"),
    (
        CRYPT_ACTIVATE_SUBMIT_FROM_CRYPT_CPUS,
        "submit-from-crypt-cpus",
    ),
    (CRYPT_ACTIVATE_NO_JOURNAL, "no-journal"),
    (CRYPT_ACTIVATE_NO_READ_WORKQUEUE, "no-read-workqueue"),
    (CRYPT_ACTIVATE_NO_WRITE_WORKQUEUE, "no-write-workqueue"),
    (CRYPT_ACTIVATE_HIGH_PRIORITY, "high_priority"),
];

/// How much of the area of a slot is used for a key of this size. The rest is there for alignment.
pub fn af_size(key_size: u32) -> u64 {
    (u64::from(key_size) * u64::from(AF_STRIPES)).next_multiple_of(512)
}

/// Bytes on the device
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Area {
    pub offset: u64,
    pub size: u64,
}

impl Area {
    pub fn end(self) -> u64 {
        self.offset.saturating_add(self.size)
    }
}

/// What somebody has to know about to use the volume at all
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Requirements(u32);

/// `requirements_flags`
const REQUIREMENTS: [(Requirements, u32, &str); 6] = [
    (Requirements::OFFLINE_REENCRYPT, 1, "offline-reencrypt"),
    (Requirements::ONLINE_REENCRYPT, 2, "online-reencrypt-v2"),
    (Requirements::ONLINE_REENCRYPT, 3, "online-reencrypt-v3"),
    (Requirements::ONLINE_REENCRYPT, 1, "online-reencrypt"),
    (Requirements::INLINE_HW_TAGS, 1, "inline-hw-tags"),
    (Requirements::OPAL, 1, "opal"),
];

impl BitOr for Requirements {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl BitOrAssign for Requirements {
    fn bitor_assign(&mut self, other: Self) {
        self.0 |= other.0;
    }
}

impl Requirements {
    pub const NONE: Self = Self(0);
    pub const OFFLINE_REENCRYPT: Self = Self(1 << 0);
    pub const ONLINE_REENCRYPT: Self = Self(1 << 1);
    pub const OPAL: Self = Self(1 << 2);
    pub const INLINE_HW_TAGS: Self = Self(1 << 3);
    pub const UNKNOWN: Self = Self(1 << 31);

    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// As `crypt_persistent_flags_get()` has them
    pub fn bits(self) -> u32 {
        self.0
    }

    fn names(root: &Object) -> Vec<&str> {
        let mandatory = root
            .get("config")
            .and_then(|c| c.get("requirements")?.get("mandatory"));
        let names = mandatory.and_then(Value::as_array);
        names
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect()
    }

    fn by_name(name: &str) -> Self {
        let known = REQUIREMENTS.iter().find(|(.., n)| *n == name);
        known.map_or(Self::UNKNOWN, |(r, ..)| *r)
    }

    pub fn of(root: &Object) -> Self {
        let names = Self::names(root);
        names
            .into_iter()
            .fold(Self::NONE, |all, n| all | Self::by_name(n))
    }

    /// Of any version, also of one that is not known
    pub fn has_online_reencryption(root: &Object) -> bool {
        Self::names(root).into_iter().any(|n| {
            let version = n.strip_prefix("online-reencrypt");
            version.is_some_and(|v| {
                v.is_empty() || v.strip_prefix("-v").and_then(json::decimal).is_some()
            })
        })
    }
}

/// One of the parts of a volume
#[derive(Clone, Copy)]
pub struct Segment<'a>(pub &'a Object);

impl<'a> Segment<'a> {
    fn number(self, name: &str) -> u64 {
        json::string_u64(self.0, name).unwrap_or_default()
    }

    pub fn kind(self) -> &'a str {
        json::string(self.0, "type").unwrap_or_default()
    }

    /// In bytes
    pub fn offset(self) -> u64 {
        self.number("offset")
    }

    /// In bytes, `None` for all there is
    pub fn size(self) -> Option<u64> {
        json::string_u64(self.0, "size").ok()
    }

    /// The number of the first sector for the initialization vectors, in units of 512 bytes
    pub fn iv_tweak(self) -> u64 {
        self.number("iv_tweak")
    }

    pub fn cipher(self) -> Option<&'a str> {
        json::string(self.0, "encryption").ok()
    }

    pub fn sector_size(self) -> u32 {
        json::integer_u32(self.0, "sector_size").unwrap_or(512)
    }

    /// The kind of tags, and the size of their key if it is not the usual one.
    pub fn integrity(self) -> Option<(&'a str, Option<u32>)> {
        let i = json::object(self.0, "integrity").ok()?;
        Some((
            json::string(i, "type").ok()?,
            json::integer_u32(i, "key_size").ok(),
        ))
    }

    /// `LUKS2_integrity_compatible()`: a journal with a key of its own must not be ignored.
    pub fn journal_is_plain(self) -> bool {
        let none = |i: &Object, name| json::string(i, name) == Ok("none");
        json::object(self.0, "integrity")
            .is_ok_and(|i| none(i, "journal_encryption") && none(i, "journal_integrity"))
    }

    fn flags(self) -> impl Iterator<Item = &'a str> {
        let flags = self.0.get("flags").and_then(Value::as_array);
        flags.into_iter().flatten().filter_map(Value::as_str)
    }

    pub fn has_flag(self, flag: &str) -> bool {
        self.flags().any(|f| f == flag)
    }

    /// These describe the state before or after a reencryption, not what is on the disk.
    pub fn is_backup(self) -> bool {
        self.flags().any(|f| f.starts_with("backup-"))
    }

    /// `json_segment_cmp()`: whether both are encrypted in the same way.
    pub fn is_like(self, other: Self) -> bool {
        self.kind() == other.kind()
            && (self.kind() != "crypt"
                || self.sector_size() == other.sector_size() && self.cipher() == other.cipher())
    }
}

/// The JSON as a whole
#[derive(Clone, PartialEq)]
pub struct Metadata(Object);

impl fmt::Debug for Metadata {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text())
    }
}

fn ids(o: Option<&Object>) -> impl Iterator<Item = (u32, &Object)> {
    let all = o.into_iter().flatten();
    all.filter_map(|(name, v)| Some((json::id(name)?, v.as_object()?)))
}

impl Metadata {
    /// `parse_and_validate_json()`: what is in the area of a header of this size, and how many bytes of it. Known mistakes are corrected.
    pub fn parse(area: &[u8], header_size: u64) -> Checked<(Self, u64)> {
        if area.first() != Some(&b'{') {
            return Err("it does not begin with an object".into());
        }
        let (value, end) = json::parse_prefix(area)?;
        if end >= area.len() || area[end..].iter().any(|b| *b != 0) {
            return Err("there is something behind the object".into());
        }
        let Value::Object(root) = value else {
            return Err("it is no object".into());
        };
        let mut m = Self(root);
        if let Err(e) = validate::validate(&m, header_size) {
            log_debug!("Repairing JSON metadata: {e}.");
            validate::repair(&mut m.0);
            validate::validate(&m, header_size)?;
        }
        Ok((m, end as u64))
    }

    /// With nothing in it but sizes
    pub fn new(metadata_size: u64, keyslots_size: u64) -> Self {
        let mut root = Object::new();
        for name in ["keyslots", "tokens", "segments", "digests"] {
            root.insert(name.to_owned(), json!({}));
        }
        root.insert(
            "config".to_owned(),
            json!({
                "json_size": (metadata_size - BINARY as u64).to_string(),
                "keyslots_size": keyslots_size.to_string(),
            }),
        );
        Self(root)
    }

    pub fn root(&self) -> &Object {
        &self.0
    }

    pub fn text(&self) -> String {
        serde_json::to_string(&self.0).unwrap_or_default()
    }

    /// As it goes to the disk
    pub fn bytes(&self) -> Vec<u8> {
        json::to_bytes(&self.text())
    }

    /// Whether it does, with a NUL behind it
    pub fn fits(&self) -> bool {
        (self.bytes().len() as u64) < self.metadata_size() - BINARY as u64
    }

    pub fn section(&self, name: &str) -> Option<&Object> {
        self.0.get(name)?.as_object()
    }

    pub fn section_mut(&mut self, name: &str) -> Result<&mut Object> {
        let section = self.0.get_mut(name).and_then(Value::as_object_mut);
        section.ok_or(Errno::EINVAL)
    }

    /// All of one kind with their numbers, in the order of the JSON. That is the one in which they are tried.
    pub fn all(&self, section: &str) -> impl Iterator<Item = (u32, &Object)> {
        ids(self.section(section))
    }

    pub fn get(&self, section: &str, id: u32) -> Option<&Object> {
        self.section(section)?.get(&id.to_string())?.as_object()
    }

    fn get_mut(&mut self, section: &str, id: u32) -> Option<&mut Object> {
        let section = self.section_mut(section).ok()?;
        section.get_mut(&id.to_string())?.as_object_mut()
    }

    /// Puts something in the place of what has this number, or at the end.
    pub fn insert(&mut self, section: &str, id: u32, value: Value) -> Result {
        self.section_mut(section)?.insert(id.to_string(), value);
        Ok(())
    }

    pub fn remove(&mut self, section: &str, id: u32) -> Result {
        // The others keep their order.
        self.section_mut(section)?.shift_remove(&id.to_string());
        Ok(())
    }

    fn free(&self, section: &str, max: u32) -> Option<u32> {
        (0..max).find(|i| self.get(section, *i).is_none())
    }

    fn config_size(&self, name: &str) -> u64 {
        let config = self.section("config");
        config
            .and_then(|c| json::string_u64(c, name).ok())
            .unwrap_or_default()
    }

    /// Of one copy, with the binary part
    pub fn metadata_size(&self) -> u64 {
        self.config_size("json_size").saturating_add(BINARY as u64)
    }

    pub fn keyslots_size(&self) -> u64 {
        self.config_size("keyslots_size")
    }

    /// `LUKS2_hdr_and_areas_size()`
    pub fn size(&self) -> u64 {
        2 * self.metadata_size() + self.keyslots_size()
    }

    // Segments

    pub fn segment(&self, id: u32) -> Option<Segment<'_>> {
        self.get("segments", id).map(Segment)
    }

    /// Without those of another state
    pub fn segments(&self) -> impl Iterator<Item = (u32, Segment<'_>)> {
        let all = self.all("segments").map(|(id, s)| (id, Segment(s)));
        all.filter(|(_, s)| !s.is_backup())
    }

    pub fn segment_by_flag(&self, flag: &str) -> Option<(u32, Segment<'_>)> {
        let mut all = self.all("segments").map(|(id, s)| (id, Segment(s)));
        all.find(|(_, s)| s.has_flag(flag))
    }

    /// `LUKS2_get_default_segment()`: what the volume is, or will be after the reencryption.
    pub fn default_segment(&self) -> Option<(u32, Segment<'_>)> {
        if let Some(s) = self.segment_by_flag("backup-final") {
            return Some(s);
        }
        self.segments().next()?;
        Some((0, self.segment(0)?))
    }

    /// Where the data begin, in bytes, or will after the reencryption. 0 if they are on another device.
    pub fn data_offset(&self) -> u64 {
        if self.requirements().contains(Requirements::ONLINE_REENCRYPT)
            && let Some((_, new)) = self.segment_by_flag("backup-final")
        {
            return new.offset();
        }
        self.segments()
            .map(|(_, s)| s.offset())
            .min()
            .unwrap_or_default()
    }

    /// `LUKS2_get_data_size()`: how much there has to be at least, 0 if any size will do, and whether it can be more than that.
    pub fn data_size(&self) -> (u64, bool) {
        let mut sum = 0;
        for (_, s) in self.segments() {
            match s.size() {
                Some(size) => sum += size,
                None if sum == 0 => return (0, true),
                None => return (sum + u64::from(s.sector_size()), true),
            }
        }
        (sum, false)
    }

    // Digests

    pub fn digest_of(&self, section: &str, id: u32) -> Option<u32> {
        let mut digests = self.all("digests");
        digests
            .find(|(_, d)| json::has(d.get(section), id))
            .map(|(id, _)| id)
    }

    pub fn default_digest(&self) -> Option<u32> {
        self.digest_of("segments", self.default_segment()?.0)
    }

    pub fn free_digest(&self) -> Option<u32> {
        self.free("digests", DIGESTS_MAX)
    }

    /// Assigns a key slot or a segment to a digest, or takes it away.
    pub fn assign(&mut self, digest: u32, section: &str, id: u32, there: bool) -> Result {
        let digest = self.get_mut("digests", digest).ok_or(Errno::EINVAL)?;
        json::set(digest.get_mut(section), id, there).ok_or(Errno::EINVAL)
    }

    /// `LUKS2_digests_erase_unused()`
    pub fn erase_unused_digests(&mut self) {
        let is_empty = |d: &Value, name| {
            d.get(name)
                .and_then(Value::as_array)
                .is_some_and(Vec::is_empty)
        };
        if let Ok(digests) = self.section_mut("digests") {
            digests.retain(|_, d| !is_empty(d, "segments") || !is_empty(d, "keyslots"));
        }
    }

    /// Of the volume key, which only the slots know.
    pub fn key_size_of_digest(&self, digest: u32) -> Option<u32> {
        let slots = self.get("digests", digest)?.get("keyslots")?.as_array()?;
        let slot = json::id(slots.first()?.as_str()?)?;
        self.key_size_of_slot(slot)
    }

    pub fn key_size_of_slot(&self, slot: u32) -> Option<u32> {
        json::integer_u32(self.get("keyslots", slot)?, "key_size").ok()
    }

    // Key slots

    pub fn area(&self, slot: u32) -> Option<Area> {
        let area = json::object(self.get("keyslots", slot)?, "area").ok()?;
        Some(Area {
            offset: json::string_u64(area, "offset").ok()?,
            size: json::string_u64(area, "size").ok()?,
        })
    }

    pub fn free_slot(&self) -> Option<u32> {
        self.free("keyslots", KEYSLOTS_MAX)
    }

    pub fn priority(&self, slot: u32) -> Option<i64> {
        let slot = self.get("keyslots", slot)?;
        Some(json::integer(slot, "priority").unwrap_or(PRIORITY_NORMAL))
    }

    /// Whether the slot has a key for the segment, or for any with `None`.
    pub fn slot_is_for(&self, slot: u32, segment: Option<u32>) -> bool {
        let Some(digest) = self.digest_of("keyslots", slot) else {
            return false;
        };
        let is_for = |segment| self.digest_of("segments", segment) == Some(digest);
        match segment {
            Some(segment) => is_for(segment),
            None => self.segments().any(|(id, _)| is_for(id)),
        }
    }

    /// `LUKS2_keyslot_active_count()` for the default segment
    pub fn active_slots(&self) -> usize {
        let Some((segment, _)) = self.default_segment() else {
            return 0;
        };
        let slots = self.all("keyslots");
        slots
            .filter(|(id, _)| self.slot_is_for(*id, Some(segment)))
            .count()
    }

    /// `LUKS2_keyslot_info()`, one of the `CRYPT_SLOT_*`
    pub fn slot_status(&self, slot: i32) -> i32 {
        let Some(slot) = u32::try_from(slot).ok().filter(|k| *k < KEYSLOTS_MAX) else {
            return CRYPT_SLOT_INVALID;
        };
        if self.get("keyslots", slot).is_none() {
            return CRYPT_SLOT_INACTIVE;
        }
        let digest = self
            .digest_of("keyslots", slot)
            .and_then(|d| self.get("digests", d));
        let segments = digest.and_then(|d| d.get("segments")?.as_array());
        if segments.is_none_or(Vec::is_empty) {
            return CRYPT_SLOT_UNBOUND;
        }
        let default = self.default_segment().map(|(id, _)| id);
        if self.active_slots() == 1 && default.is_some_and(|s| self.slot_is_for(slot, Some(s))) {
            return CRYPT_SLOT_ACTIVE_LAST;
        }
        CRYPT_SLOT_ACTIVE
    }

    /// Forgets a slot, and that digests and tokens were for it.
    pub fn remove_slot(&mut self, slot: u32) -> Result {
        // A slot that nobody knows the kind of stays in them, as with libcryptsetup. The check of the header refuses that then.
        let kind = self
            .get("keyslots", slot)
            .and_then(|k| json::string(k, "type").ok());
        if matches!(kind, Some("luks2" | "reencrypt")) {
            for section in ["digests", "tokens"] {
                for o in self.section_mut(section)?.values_mut() {
                    json::set(o.get_mut("keyslots"), slot, false).ok_or(Errno::EINVAL)?;
                }
            }
        }
        self.remove("keyslots", slot)
    }

    // Tokens

    pub fn free_token(&self) -> Option<u32> {
        self.free("tokens", TOKENS_MAX)
    }

    pub fn assign_token(&mut self, token: u32, slot: u32, there: bool) -> Result {
        let token = self.get_mut("tokens", token).ok_or(Errno::EINVAL)?;
        json::set(token.get_mut("keyslots"), slot, there).ok_or(Errno::EINVAL)
    }

    // Config

    pub fn requirements(&self) -> Requirements {
        Requirements::of(&self.0)
    }

    /// The version of the one for a reencryption, as far as it is known
    pub fn reencryption_version(&self) -> Option<u32> {
        let names = Requirements::names(&self.0);
        let versions = names.iter().filter_map(|name| {
            let known = REQUIREMENTS.iter().find(|(.., n)| n == name)?;
            (known.0 == Requirements::ONLINE_REENCRYPT).then_some(known.1)
        });
        versions.into_iter().next()
    }

    /// `LUKS2_config_set_requirement_version()`, or without a version takes the requirement away.
    pub fn set_requirement(&mut self, which: Requirements, version: Option<u32>) -> Result {
        let mut names: Vec<Value> = Requirements::names(&self.0)
            .into_iter()
            .filter(|n| {
                let r = Requirements::by_name(n);
                r != Requirements::UNKNOWN && r != which
            })
            .map(Value::from)
            .collect();
        if let Some(version) = version {
            let known = REQUIREMENTS
                .iter()
                .find(|(r, v, _)| *r == which && *v == version);
            names.push(Value::from(known.ok_or(Errno::EINVAL)?.2));
        }
        let config = self.section_mut("config")?;
        let requirements = config
            .entry("requirements")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or(Errno::EINVAL)?;
        if names.is_empty() {
            requirements.shift_remove("mandatory");
        } else {
            requirements.insert("mandatory".to_owned(), Value::Array(names));
        }
        if requirements.is_empty() {
            config.shift_remove("requirements");
        }
        Ok(())
    }

    /// The `CRYPT_ACTIVATE_*` flags that are used whenever the volume is activated
    pub fn flags(&self) -> u32 {
        let names = self
            .section("config")
            .and_then(|c| c.get("flags")?.as_array());
        let names = names.into_iter().flatten().filter_map(Value::as_str);
        names.fold(0, |all, name| {
            let known = FLAGS.iter().find(|(_, n)| *n == name);
            if known.is_none() {
                log_info!("Ignored unknown flag {name}.");
            }
            all | known.map_or(0, |(flag, _)| *flag)
        })
    }

    pub fn set_flags(&mut self, flags: u32) -> Result {
        let names = FLAGS.iter().filter(|(flag, _)| flags & flag != 0);
        let names = names.map(|(_, name)| Value::from(*name)).collect();
        self.section_mut("config")?
            .insert("flags".to_owned(), names);
        Ok(())
    }
}

#[cfg(test)]
#[path = "../tests/luks2_metadata.rs"]
mod tests;
