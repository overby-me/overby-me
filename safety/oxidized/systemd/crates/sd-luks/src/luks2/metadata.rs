//! The metadata of LUKS2 in JSON, section 3 of the description of the format.
//!
//! What was read stays as it is, with all that nobody here knows about, and so does its order. [`Metadata`] has what we know next to it.
//! Every change is made to the JSON and then goes through the same checks as a header that is read, so that nothing is written
//! that would be refused later.

use sd_basic::hexdecoct::{base64mem, unbase64mem};
use sd_basic::{Errno, Result, log_debug};
use serde_json::Value;

use sd_crypt::cipher::CipherSpec;

/// How many there can be of each. Their names are the numbers below.
pub const KEYSLOTS_MAX: u32 = 32;
pub const TOKENS_MAX: u32 = 32;
/// For digests and segments nobody says how many there can be, but they have to fit into the area for JSON.
const NO_LIMIT: u32 = u32::MAX;

pub const AF_STRIPES: u32 = 4000;

/// What is wrong with a header, for the log
type Checked<T> = std::result::Result<T, String>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kdf {
    Pbkdf2 {
        hash: String,
        iterations: u32,
        salt: Vec<u8>,
    },
    Argon2 {
        /// Argon2id, otherwise Argon2i
        id: bool,
        time: u32,
        memory_kb: u32,
        threads: u32,
        salt: Vec<u8>,
    },
    /// The slot cannot be opened.
    Unknown(String),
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

    pub fn overlaps(self, other: Self) -> bool {
        self.offset < other.end() && other.offset < self.end()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyslotKind {
    Luks2 {
        encryption: String,
        encryption_key_size: u32,
        af_hash: String,
        kdf: Kdf,
    },
    Reencrypt(Box<Reencrypt>),
    /// Of a type that nobody has told us about
    Unknown(String),
}

/// The state of a reencryption that is under way
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reencrypt {
    pub mode: String,
    pub direction: String,
    pub area_type: String,
    pub hash: Option<String>,
    pub sector_size: Option<u32>,
    pub shift_size: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Keyslot {
    pub id: u32,
    pub key_size: u32,
    pub priority: u32,
    pub area: Option<Area>,
    pub kind: KeyslotKind,
}

/// Only used if somebody asks for this slot
pub const PRIORITY_IGNORE: u32 = 0;
pub const PRIORITY_NORMAL: u32 = 1;
pub const PRIORITY_PREFER: u32 = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Digest {
    pub id: u32,
    pub keyslots: Vec<u32>,
    pub segments: Vec<u32>,
    /// `None` for a type that we do not know
    pub pbkdf2: Option<Pbkdf2Digest>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pbkdf2Digest {
    pub hash: String,
    pub iterations: u32,
    pub salt: Vec<u8>,
    pub digest: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentIntegrity {
    pub kind: String,
    pub journal_encryption: String,
    pub journal_integrity: String,
    pub key_size: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SegmentKind {
    Crypt {
        encryption: CipherSpec,
        /// The number of the first sector for the initialization vectors, but in bytes
        iv_tweak: u64,
        sector_size: u32,
        integrity: Option<SegmentIntegrity>,
    },
    Linear,
    /// Hardware encryption among others
    Unknown(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    pub id: u32,
    /// In bytes
    pub offset: u64,
    /// In bytes, `None` for all there is
    pub size: Option<u64>,
    pub flags: Vec<String>,
    pub kind: SegmentKind,
}

impl Segment {
    /// These describe the state before or after a reencryption, not what is on the disk.
    pub fn is_backup(&self) -> bool {
        self.flags.iter().any(|f| f.starts_with("backup-"))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token {
    pub id: u32,
    pub kind: String,
    pub keyslots: Vec<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Metadata {
    json: Value,
    pub keyslots: Vec<Keyslot>,
    pub digests: Vec<Digest>,
    pub segments: Vec<Segment>,
    pub tokens: Vec<Token>,
    pub keyslots_size: u64,
    pub flags: Vec<String>,
    pub requirements: Vec<String>,
}

type Object = serde_json::Map<String, Value>;

fn field<'a>(o: &'a Object, name: &str) -> Checked<&'a Value> {
    o.get(name).ok_or_else(|| format!("\"{name}\" is missing"))
}

fn object<'a>(o: &'a Object, name: &str) -> Checked<&'a Object> {
    field(o, name)?
        .as_object()
        .ok_or_else(|| format!("\"{name}\" is no object"))
}

fn string<'a>(o: &'a Object, name: &str) -> Checked<&'a str> {
    field(o, name)?
        .as_str()
        .ok_or_else(|| format!("\"{name}\" is no string"))
}

fn u32_of(o: &Object, name: &str) -> Checked<u32> {
    field(o, name)?
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| format!("\"{name}\" is no number, or too large"))
}

fn optional<T>(
    o: &Object,
    name: &str,
    f: impl FnOnce(&Object, &str) -> Checked<T>,
) -> Checked<Option<T>> {
    o.contains_key(name).then(|| f(o, name)).transpose()
}

/// Numbers of 64 bits are strings, only with digits.
fn parse_u64(s: &str) -> Option<u64> {
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse().ok())
        .flatten()
}

fn string_u64(o: &Object, name: &str) -> Checked<u64> {
    parse_u64(string(o, name)?).ok_or_else(|| format!("\"{name}\" is no number in a string"))
}

fn base64(o: &Object, name: &str) -> Checked<Vec<u8>> {
    unbase64mem(string(o, name)?).map_err(|_e| format!("\"{name}\" is no base64"))
}

fn strings(o: &Object, name: &str) -> Checked<Vec<String>> {
    let array = field(o, name)?
        .as_array()
        .ok_or_else(|| format!("\"{name}\" is no array"))?;
    array
        .iter()
        .map(|v| v.as_str().map(str::to_owned))
        .collect::<Option<_>>()
        .ok_or_else(|| format!("\"{name}\" has more than strings in it"))
}

/// The name of an object, which is its number.
fn number(name: &str, max: u32) -> Checked<u32> {
    parse_u64(name)
        .and_then(|n| u32::try_from(n).ok())
        // With leading zeros two names would be the same.
        .filter(|n| *n < max && n.to_string() == name)
        .ok_or_else(|| format!("\"{name}\" is no number for this kind of object"))
}

fn numbers(o: &Object, name: &str, max: u32) -> Checked<Vec<u32>> {
    let mut out = Vec::new();
    for s in strings(o, name)? {
        let n = number(&s, max)?;
        if out.contains(&n) {
            return Err(format!("\"{name}\" has {n} twice"));
        }
        out.push(n);
    }
    Ok(out)
}

fn cipher(o: &Object, name: &str) -> Checked<CipherSpec> {
    let s = string(o, name)?;
    CipherSpec::parse(s).ok_or_else(|| format!("\"{s}\" is no cipher"))
}

/// All objects of a kind, with their numbers, in order.
fn all<T>(
    root: &Object,
    name: &str,
    max: u32,
    parse: impl Fn(u32, &Object) -> Checked<T>,
) -> Checked<Vec<T>> {
    let mut out = Vec::new();
    for (key, value) in object(root, name)? {
        let id = number(key, max).map_err(|e| format!("{name}: {e}"))?;
        let value = value
            .as_object()
            .ok_or_else(|| format!("{name} {id} is no object"))?;
        let parsed = parse(id, value).map_err(|e| format!("{name} {id}: {e}"))?;
        out.push((id, parsed));
    }
    out.sort_by_key(|(id, _)| *id);
    Ok(out.into_iter().map(|(_, v)| v).collect())
}

/// The type of an object, which is never empty.
fn type_of(o: &Object) -> Checked<&str> {
    let kind = string(o, "type")?;
    if kind.is_empty() {
        return Err("the type is empty".to_owned());
    }
    Ok(kind)
}

fn parse_kdf(o: &Object) -> Checked<Kdf> {
    let kind = type_of(o)?;
    let salt = base64(o, "salt")?;
    if salt.is_empty() {
        return Err("the salt is empty".to_owned());
    }
    Ok(match kind {
        "pbkdf2" => Kdf::Pbkdf2 {
            hash: string(o, "hash")?.to_owned(),
            iterations: u32_of(o, "iterations")?,
            salt,
        },
        "argon2i" | "argon2id" => Kdf::Argon2 {
            id: kind == "argon2id",
            time: u32_of(o, "time")?,
            memory_kb: u32_of(o, "memory")?,
            threads: u32_of(o, "cpus")?,
            salt,
        },
        other => Kdf::Unknown(other.to_owned()),
    })
}

/// How much of the area of a slot is used for a key of this size. The rest is there for alignment.
pub fn af_size(key_size: u32) -> u64 {
    (u64::from(key_size) * u64::from(AF_STRIPES)).next_multiple_of(512)
}

fn parse_keyslot(id: u32, o: &Object) -> Checked<Keyslot> {
    let kind = type_of(o)?;
    let key_size = u32_of(o, "key_size")?;
    let area = object(o, "area")?;
    let area_type = string(area, "type")?;
    let priority = optional(o, "priority", u32_of)?.unwrap_or(PRIORITY_NORMAL);
    if priority > PRIORITY_PREFER {
        return Err(format!("the priority {priority} does not exist"));
    }
    let place = Area {
        offset: string_u64(area, "offset")?,
        size: string_u64(area, "size")?,
    };
    let kind = match kind {
        "luks2" => {
            if key_size == 0 {
                return Err("the key has no size".to_owned());
            }
            if area_type != "raw" {
                return Err(format!(
                    "an area of the type \"{area_type}\" does not belong there"
                ));
            }
            if place.size < af_size(key_size) {
                return Err("the area is too small".to_owned());
            }
            let af = object(o, "af")?;
            let (af_type, stripes) = (string(af, "type")?, u32_of(af, "stripes")?);
            if af_type != "luks1" || stripes != AF_STRIPES {
                return Err(format!(
                    "the splitter {af_type} with {stripes} stripes is not known"
                ));
            }
            cipher(area, "encryption")?;
            KeyslotKind::Luks2 {
                encryption: string(area, "encryption")?.to_owned(),
                encryption_key_size: u32_of(area, "key_size")?,
                af_hash: string(af, "hash")?.to_owned(),
                kdf: parse_kdf(object(o, "kdf")?)?,
            }
        }
        "reencrypt" => {
            if key_size != 1 {
                return Err("the size is not 1".to_owned());
            }
            KeyslotKind::Reencrypt(Box::new(Reencrypt {
                mode: string(o, "mode")?.to_owned(),
                direction: string(o, "direction")?.to_owned(),
                area_type: area_type.to_owned(),
                hash: optional(area, "hash", |o, n| string(o, n).map(str::to_owned))?,
                sector_size: optional(area, "sector_size", u32_of)?,
                shift_size: optional(area, "shift_size", string_u64)?,
            }))
        }
        other => KeyslotKind::Unknown(other.to_owned()),
    };
    Ok(Keyslot {
        id,
        key_size,
        priority,
        area: Some(place),
        kind,
    })
}

fn parse_digest(id: u32, o: &Object) -> Checked<Digest> {
    let known = type_of(o)? == "pbkdf2";
    Ok(Digest {
        id,
        keyslots: numbers(o, "keyslots", KEYSLOTS_MAX)?,
        segments: numbers(o, "segments", NO_LIMIT)?,
        pbkdf2: if known {
            Some(Pbkdf2Digest {
                hash: string(o, "hash")?.to_owned(),
                iterations: u32_of(o, "iterations")?,
                salt: base64(o, "salt")?,
                digest: base64(o, "digest")?,
            })
        } else {
            None
        },
    })
}

fn parse_segment(id: u32, o: &Object) -> Checked<Segment> {
    let kind = match type_of(o)? {
        "crypt" => {
            let sector_size = u32_of(o, "sector_size")?;
            if !(512..=4096).contains(&sector_size) || !sector_size.is_power_of_two() {
                return Err(format!("sectors of {sector_size} bytes do not exist"));
            }
            let integrity = |o: &Object, name: &str| {
                let i = object(o, name)?;
                Ok(SegmentIntegrity {
                    kind: string(i, "type")?.to_owned(),
                    journal_encryption: string(i, "journal_encryption")?.to_owned(),
                    journal_integrity: string(i, "journal_integrity")?.to_owned(),
                    key_size: optional(i, "key_size", u32_of)?,
                })
            };
            SegmentKind::Crypt {
                encryption: cipher(o, "encryption")?,
                iv_tweak: string_u64(o, "iv_tweak")?,
                sector_size,
                integrity: optional(o, "integrity", integrity)?,
            }
        }
        "linear" => SegmentKind::Linear,
        other => SegmentKind::Unknown(other.to_owned()),
    };
    let size = match string(o, "size")? {
        "dynamic" => None,
        _ => Some(string_u64(o, "size")?),
    };
    let offset = string_u64(o, "offset")?;
    let unit = match kind {
        SegmentKind::Crypt { sector_size, .. } => u64::from(sector_size),
        _ => 512,
    };
    let tweak = match kind {
        SegmentKind::Crypt { iv_tweak, .. } => iv_tweak,
        _ => 0,
    };
    if !offset.is_multiple_of(512)
        || !tweak.is_multiple_of(unit)
        || size.is_some_and(|s| s == 0 || !s.is_multiple_of(unit))
    {
        return Err("it does not consist of whole sectors".to_owned());
    }
    Ok(Segment {
        id,
        offset,
        size,
        flags: optional(o, "flags", strings)?.unwrap_or_default(),
        kind,
    })
}

fn parse_token(id: u32, o: &Object) -> Checked<Token> {
    Ok(Token {
        id,
        kind: type_of(o)?.to_owned(),
        keyslots: numbers(o, "keyslots", KEYSLOTS_MAX)?,
    })
}

impl Metadata {
    /// Everything that [`Self::check()`] can say about JSON, `EINVAL` if it is not as described. `header_size` is that of one copy.
    pub fn new(json: Value, header_size: u64) -> Result<Self> {
        Self::check(json, header_size).map_err(|e| {
            log_debug!("LUKS2 metadata are not valid: {e}.");
            Errno::EINVAL
        })
    }

    fn check(json: Value, header_size: u64) -> Checked<Self> {
        let root = json.as_object().ok_or("the metadata are no object")?;
        let config = object(root, "config")?;
        let metadata = Self {
            keyslots: all(root, "keyslots", KEYSLOTS_MAX, parse_keyslot)?,
            digests: all(root, "digests", NO_LIMIT, parse_digest)?,
            segments: all(root, "segments", NO_LIMIT, parse_segment)?,
            tokens: all(root, "tokens", TOKENS_MAX, parse_token)?,
            keyslots_size: string_u64(config, "keyslots_size")?,
            flags: optional(config, "flags", strings)?.unwrap_or_default(),
            requirements: match config.get("requirements") {
                None => Vec::new(),
                Some(_) => {
                    let r = object(config, "requirements")?;
                    // Another kind than "mandatory" would be something to know about as well.
                    if let Some(other) = r.keys().find(|k| *k != "mandatory") {
                        return Err(format!(
                            "requirements of the kind \"{other}\" are not known"
                        ));
                    }
                    optional(r, "mandatory", strings)?.unwrap_or_default()
                }
            },
            json: Value::Null,
        };
        if string_u64(config, "json_size")? != header_size - 4096 {
            return Err("\"json_size\" is not that of the header".to_owned());
        }
        metadata.check_relations(header_size)?;
        Ok(Self { json, ..metadata })
    }

    fn check_relations(&self, header_size: u64) -> Checked<()> {
        if !self.keyslots_size.is_multiple_of(4096) {
            return Err("the area for key slots is not aligned".to_owned());
        }
        let begin = 2 * header_size;
        let end = begin
            .checked_add(self.keyslots_size)
            .ok_or("the area for key slots is too large")?;
        for (i, k) in self.keyslots.iter().enumerate() {
            let Some(area) = k.area else { continue };
            if area.size == 0 || area.offset < begin || area.end() > end {
                return Err(format!("the area of key slot {} is somewhere else", k.id));
            }
            let mut before = self.keyslots[..i].iter();
            if let Some(o) = before.find(|o| o.area.is_some_and(|o| o.overlaps(area))) {
                return Err(format!("the key slots {} and {} overlap", o.id, k.id));
            }
        }
        self.check_segments(end)?;
        for d in &self.digests {
            if let Some(k) = d.keyslots.iter().find(|k| self.keyslot(**k).is_none()) {
                return Err(format!(
                    "digest {} is for key slot {k}, which does not exist",
                    d.id
                ));
            }
            if let Some(s) = d.segments.iter().find(|s| self.segment(**s).is_none()) {
                return Err(format!(
                    "digest {} is for segment {s}, which does not exist",
                    d.id
                ));
            }
        }
        for t in &self.tokens {
            if let Some(k) = t.keyslots.iter().find(|k| self.keyslot(**k).is_none()) {
                return Err(format!(
                    "token {} is for key slot {k}, which does not exist",
                    t.id
                ));
            }
        }
        for k in &self.keyslots {
            let digests = self.digests.iter().filter(|d| d.keyslots.contains(&k.id));
            if digests.count() != 1 {
                return Err(format!("key slot {} does not have one digest", k.id));
            }
        }
        Ok(())
    }

    /// They follow each other without a gap, and so do their numbers. Those that are no longer or not yet true come last. `header_end` is
    /// where data can begin.
    fn check_segments(&self, header_end: u64) -> Checked<()> {
        if self.segments.iter().zip(0..).any(|(s, i)| s.id != i) {
            return Err("a segment is missing".to_owned());
        }
        let active: Vec<&Segment> = self.active_segments().collect();
        if active.is_empty() {
            return Err("there is no segment".to_owned());
        }
        if self.segments[..active.len()].iter().any(Segment::is_backup) {
            return Err("a segment for later is among those of now".to_owned());
        }
        let reencrypted = |k: &Keyslot| matches!(k.kind, KeyslotKind::Reencrypt(_));
        let in_reencryption = self.keyslots.iter().any(reencrypted);
        let required = |r: &String| r.starts_with("online-reencrypt");
        if in_reencryption != self.requirements.iter().any(required)
            || !in_reencryption && active.len() != self.segments.len()
        {
            return Err("only half of the header says that it is being reencrypted".to_owned());
        }
        // 0 is for data on another device.
        if active[0].offset != 0 && active[0].offset < header_end {
            return Err("the data overlaps with the header".to_owned());
        }
        for (a, b) in active.iter().zip(&active[1..]) {
            if a.size.and_then(|s| a.offset.checked_add(s)) != Some(b.offset) {
                return Err(format!(
                    "segment {} does not begin where the one before ends",
                    b.id
                ));
            }
        }
        for s in &self.segments {
            let digests = self.digests.iter().filter(|d| d.segments.contains(&s.id));
            match (&s.kind, digests.count()) {
                (SegmentKind::Crypt { .. }, 1)
                | (SegmentKind::Linear | SegmentKind::Unknown(_), _) => {}
                _ => return Err(format!("segment {} does not have one digest", s.id)),
            }
        }
        Ok(())
    }

    /// As it goes to the disk.
    pub fn text(&self) -> String {
        self.json.to_string()
    }

    pub fn json(&self) -> &Value {
        &self.json
    }

    pub fn keyslot(&self, id: u32) -> Option<&Keyslot> {
        self.keyslots.iter().find(|k| k.id == id)
    }

    pub fn segment(&self, id: u32) -> Option<&Segment> {
        self.segments.iter().find(|s| s.id == id)
    }

    pub fn token(&self, id: u32) -> Option<&Token> {
        self.tokens.iter().find(|t| t.id == id)
    }

    /// What the volume consists of now
    pub fn active_segments(&self) -> impl Iterator<Item = &Segment> {
        self.segments.iter().filter(|s| !s.is_backup())
    }

    pub fn digest_of_keyslot(&self, id: u32) -> Option<&Digest> {
        self.digests.iter().find(|d| d.keyslots.contains(&id))
    }

    pub fn digest_of_segment(&self, id: u32) -> Option<&Digest> {
        self.digests.iter().find(|d| d.segments.contains(&id))
    }

    /// Whether a key for a segment is in there, and not one that somebody has only put there to keep it.
    pub fn keyslot_is_bound(&self, id: u32) -> bool {
        self.digest_of_keyslot(id)
            .is_some_and(|d| !d.segments.is_empty())
    }

    /// Changes the JSON, and checks the result. If it is refused, everything stays as it was.
    pub fn change(
        &mut self,
        header_size: u64,
        f: impl FnOnce(&mut Object) -> Option<()>,
    ) -> Result {
        let mut json = self.json.clone();
        json.as_object_mut().and_then(f).ok_or(Errno::EINVAL)?;
        *self = Self::new(json, header_size)?;
        Ok(())
    }
}

/// The JSON of [`Pbkdf2Digest`], still without anything that it is for
pub fn digest_json(d: &Pbkdf2Digest) -> Value {
    serde_json::json!({
        "type": "pbkdf2",
        "keyslots": [],
        "segments": [],
        "hash": d.hash,
        "iterations": d.iterations,
        "salt": base64mem(&d.salt),
        "digest": base64mem(&d.digest),
    })
}

/// The JSON of a slot of the type `luks2`
pub fn keyslot_json(
    key_size: u32,
    area: Area,
    encryption: &str,
    encryption_key_size: u32,
    af_hash: &str,
    kdf: &Kdf,
) -> Value {
    let kdf = match kdf {
        Kdf::Pbkdf2 {
            hash,
            iterations,
            salt,
        } => serde_json::json!({
            "type": "pbkdf2",
            "hash": hash,
            "iterations": iterations,
            "salt": base64mem(salt),
        }),
        Kdf::Argon2 {
            id,
            time,
            memory_kb,
            threads,
            salt,
        } => serde_json::json!({
            "type": if *id { "argon2id" } else { "argon2i" },
            "time": time,
            "memory": memory_kb,
            "cpus": threads,
            "salt": base64mem(salt),
        }),
        Kdf::Unknown(_) => Value::Null,
    };
    serde_json::json!({
        "type": "luks2",
        "key_size": key_size,
        "af": {
            "type": "luks1",
            "stripes": AF_STRIPES,
            "hash": af_hash,
        },
        "area": {
            "type": "raw",
            "offset": area.offset.to_string(),
            "size": area.size.to_string(),
            "encryption": encryption,
            "key_size": encryption_key_size,
        },
        "kdf": kdf,
    })
}

/// Adds or removes a number in one of the lists of an object.
pub fn set_member(list: &mut Value, id: u32, there: bool) -> Option<()> {
    let list = list.as_array_mut()?;
    let id = id.to_string();
    list.retain(|v| v.as_str() != Some(&id));
    if there {
        list.push(Value::String(id));
    }
    Some(())
}

#[cfg(test)]
#[path = "../tests/luks2_metadata.rs"]
mod tests;
