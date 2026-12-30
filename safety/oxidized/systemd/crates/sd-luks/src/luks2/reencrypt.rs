//! Volumes whose data are being encrypted in place: `lib/luks2/luks2_reencrypt.c` and `luks2_reencrypt_digest.c`.
//!
//! Only what `systemd-repart` does is here: encrypting a device that nobody uses, from its end, while the data move to make room for the
//! header. A volume that somebody else has begun to reencrypt can be activated, as long as nothing was interrupted in the middle of a piece.
//!
//! The device has a header of `shift` bytes at its beginning in the end. The first `shift` bytes of data are put behind all others first.
//! Then each piece, beginning with the last one, is encrypted to where it belongs, which is `shift` bytes further on: what is there has
//! been moved already. The metadata say before each piece what is about to happen, and afterwards what has.

use std::os::fd::{AsFd, OwnedFd};
use std::rc::Rc;

use nix::fcntl::OFlag;
use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result, log_debug, log_error};
use sd_crypt::device::{Device, SECTOR_SIZE, Usable};
use sd_crypt::dm::Target;
use sd_crypt::params::CRYPT_ACTIVATE_SHARED;
use sd_crypt::table::{CryptKey, CryptTable, linear as linear_target};
use serde_json::{Value, json};

use super::Luks2;
use super::header::{Header, Repair};
use super::keyslot::{create_digest, find_area, verify_digest};
use super::metadata::{Area, KEYSLOTS_SIZE_MAX, Metadata, Requirements, Segment};
use crate::cipher;
use crate::device::{self, wipe_random, write_at};
use crate::json::{self, Object};
use crate::lock::Lock;
use crate::pbkdf::Pbkdf;
use crate::storage::{Encryption, Storage};

/// `LUKS2_REENCRYPT_REQ_VERSION`
const VERSION: u32 = 2;

const OLD: &str = "backup-previous";
const NEW: &str = "backup-final";
const MOVED: &str = "backup-moved-segment";
const HOT: &str = "in-reencryption";

/// `crypt_reencrypt_info`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    None,
    /// It can go on at any time.
    Clean,
    /// Somebody was interrupted in the middle of a piece.
    Crash,
}

impl Metadata {
    pub fn reencryption(&self) -> Status {
        if !self.requirements().contains(Requirements::ONLINE_REENCRYPT) {
            Status::None
        } else if self.segment_by_flag(HOT).is_some() {
            Status::Crash
        } else {
            Status::Clean
        }
    }

    fn reencryption_slot(&self) -> Option<(u32, &Object)> {
        let mut slots = self.all("keyslots");
        slots.find(|(_, k)| json::string(k, "type") == Ok("reencrypt"))
    }

    fn shift(&self) -> u64 {
        let area = self
            .reencryption_slot()
            .and_then(|(_, k)| json::object(k, "area").ok());
        area.and_then(|a| json::string_u64(a, "shift_size").ok())
            .unwrap_or_default()
    }

    /// The digests of the keys that the volume had before and will have afterwards. One of them may have none, and both can be the same.
    pub fn reencryption_digests(&self) -> [Option<u32>; 2] {
        [OLD, NEW].map(|flag| self.digest_of("segments", self.segment_by_flag(flag)?.0))
    }

    /// `LUKS2_reencrypt_data_offset()`: what the offsets of the segments are relative to, in bytes.
    pub fn moving_data_offset(&self) -> u64 {
        let forward = self
            .reencryption_slot()
            .is_some_and(|(_, k)| json::string(k, "direction") == Ok("forward"));
        let shift = if self.reencryption() == Status::Clean && forward {
            self.shift()
        } else {
            0
        };
        self.data_offset() + shift
    }
}

/// A piece of what the digest of the reencryption is over: strings as they are, numbers with their first byte first.
fn serialize(out: &mut Vec<u8>, o: &Object, fields: &[(&str, char)]) -> Option<()> {
    for (name, kind) in fields {
        match (*kind, o.get(*name)?) {
            ('s', Value::String(s)) if (1..=64).contains(&s.len()) => out.extend(s.as_bytes()),
            ('x', Value::String(s)) if s == "dynamic" => out.extend(s.as_bytes()),
            ('n' | 'x', Value::String(s)) => out.extend(json::decimal(s)?.to_be_bytes()),
            ('i', Value::Number(n)) => out.extend(u32::try_from(n.as_u64()?).ok()?.to_be_bytes()),
            _ => return None,
        }
    }
    Some(())
}

fn serialize_slot(out: &mut Vec<u8>, slot: &Object) -> Option<()> {
    serialize(out, slot, &[("mode", 's'), ("direction", 's')])?;
    let area = json::object(slot, "area").ok()?;
    let kind = json::string(area, "type").ok()?;
    serialize(out, area, &[("type", 's'), ("offset", 'n'), ("size", 'n')])?;
    if kind.ends_with("checksum") {
        serialize(out, area, &[("hash", 's'), ("sector_size", 'i')])?;
    }
    if kind.starts_with("datashift") {
        serialize(out, area, &[("shift_size", 'n')])?;
    }
    Some(())
}

fn serialize_segment(out: &mut Vec<u8>, segment: Segment<'_>) -> Option<()> {
    serialize(
        out,
        segment.0,
        &[("type", 's'), ("offset", 'n'), ("size", 'x')],
    )?;
    match segment.kind() {
        "crypt" => serialize(
            out,
            segment.0,
            &[("iv_tweak", 'n'), ("encryption", 's'), ("sector_size", 'i')],
        ),
        "linear" => Some(()),
        _ => None,
    }
}

/// `reencrypt_assembly_verification_data()`: the keys, and everything that nobody may change without them.
fn verification_data(m: &Metadata, keys: &[(u32, Erased)], version: u32) -> Option<Erased> {
    let mut data = vec![0x76, 0x30 + u8::try_from(version).ok()?];
    let [old, new] = m.reencryption_digests();
    for digest in [old, new.filter(|_| new != old)].into_iter().flatten() {
        let (_, key) = keys.iter().find(|(d, _)| *d == digest)?;
        data.extend_from_slice(key);
    }
    serialize_slot(&mut data, m.reencryption_slot()?.1)?;
    serialize_segment(&mut data, m.segment_by_flag(OLD)?.1)?;
    serialize_segment(&mut data, m.segment_by_flag(NEW)?.1)?;
    if let Some((_, moved)) = m.segment_by_flag(MOVED) {
        serialize_segment(&mut data, moved)?;
    }
    Some(Erased::from(data))
}

fn linear(offset: u64, size: u64) -> Value {
    json!({
        "type": "linear",
        "offset": offset.to_string(),
        "size": size.to_string(),
    })
}

/// Encrypted data at `at` from the beginning of the data
fn encrypted(new: Segment<'_>, data_offset: u64, at: u64, size: Option<u64>) -> Value {
    json!({
        "type": "crypt",
        "offset": (data_offset + at).to_string(),
        "size": size.map_or("dynamic".to_owned(), |s| s.to_string()),
        "iv_tweak": (at / SECTOR_SIZE).to_string(),
        "encryption": new.cipher(),
        "sector_size": new.sector_size(),
    })
}

fn with_flag(mut segment: Value, flag: &str) -> Value {
    segment["flags"] = json!([flag]);
    segment
}

/// `device_open_excl()`: `EBUSY` with a message if it is mapped or mounted
fn open_exclusively(data: &Device, mode: OFlag) -> Result<OwnedFd> {
    let exclusive = if data.is_block() {
        OFlag::O_EXCL
    } else {
        OFlag::empty()
    };
    data.open(mode | exclusive).inspect_err(|e| {
        if *e == Errno::EBUSY {
            log_error!(
                "Failed to open {} in exclusive mode (already mapped or mounted).",
                data.path()
            );
        }
    })
}

/// An encryption that can go on
pub struct Progress {
    key: Erased,
    /// So that nobody mounts it
    _in_use: OwnedFd,
    /// Nobody else goes on with it at the same time.
    _lock: Option<Lock>,
}

/// The piece that is encrypted next, from the beginning of the data
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Piece {
    offset: u64,
    size: u64,
}

/// `reencrypt_offset_backward_moved()`: the last piece that is not encrypted yet. The very last one of all is the first of the data, which has
/// been put somewhere else.
fn next_piece(m: &Metadata, shift: u64) -> Option<Piece> {
    let linear = m.segments().filter(|(_, s)| s.kind() == "linear");
    let left: u64 = linear.map(|(_, s)| s.size().unwrap_or_default()).sum();
    if left == 0 {
        return None;
    }
    if m.segments().filter(|(_, s)| s.kind() == "linear").count() == 1 {
        return Some(Piece {
            offset: 0,
            size: shift,
        });
    }
    let offset = left.checked_sub(shift)?;
    // What is left over is smaller than the others.
    Some(if offset < shift && offset != 0 {
        Piece {
            offset: shift,
            size: offset,
        }
    } else {
        Piece {
            offset,
            size: shift,
        }
    })
}

/// `reencrypt_assign_segments_simple()`: the segments that there are now, and behind them those that say what is going on.
fn set_segments(m: &mut Metadata, active: Vec<Value>) -> Result {
    let digest = m.reencryption_digests()[1].ok_or(Errno::EINVAL)?;
    let backup = [OLD, NEW, MOVED].map(|flag| {
        m.segment_by_flag(flag)
            .map(|(_, s)| Value::Object(s.0.clone()))
    });
    let all: Vec<Value> = active
        .into_iter()
        .chain(backup.into_iter().flatten())
        .collect();
    let ids: Vec<u32> = m.all("digests").map(|(id, _)| id).collect();
    for segment in 0..m.section("segments").map_or(0, Object::len) as u32 {
        for id in &ids {
            m.assign(*id, "segments", segment, false)?;
        }
    }
    m.section_mut("segments")?.clear();
    // libcryptsetup has the ones of the backup first in the list of the digest.
    let mut encrypted = Vec::new();
    for (segment, id) in all.into_iter().zip(0..) {
        if segment["type"] == "crypt" {
            encrypted.push((segment.get("flags").is_none_or(|f| f[0] == HOT), id));
        }
        m.insert("segments", id, segment)?;
    }
    encrypted.sort_unstable();
    for (_, id) in encrypted {
        m.assign(digest, "segments", id, true)?;
    }
    Ok(())
}

impl Luks2 {
    /// `LUKS2_reencrypt_digest_verify()`: whether the metadata of a reencryption are what somebody with the keys has written.
    pub fn verify_reencryption(&self, keys: &[(u32, Erased)]) -> Result {
        let m = self.metadata();
        let verify = || {
            let (slot, _) = m.reencryption_slot().ok_or(Errno::ENOENT)?;
            let version = m.reencryption_version().ok_or(Errno::EINVAL)?;
            let data = verification_data(m, keys, version).ok_or(Errno::EINVAL)?;
            let digest = m.digest_of("keyslots", slot).ok_or(Errno::ENOENT)?;
            // The slot of a reencryption has a size of 1, whatever its digest is over.
            super::keyslot::verify_any_size(m, digest, &data)
        };
        log_debug!("Verifying reencryption metadata.");
        verify().inspect_err(|_e| log_error!("Reencryption metadata is invalid."))
    }

    /// `LUKS2_reencrypt_lock()`: as long as this is held nobody else goes on with a reencryption. `EBUSY` if somebody does. The header is
    /// read again, since it may have changed before.
    pub fn lock_reencryption(&mut self) -> Result<Option<Lock>> {
        let name = format!("LN_LUKS2-reencryption-{}", self.header.uuid());
        let lock = self
            .locking
            .then(|| Lock::named(&name, true, false))
            .transpose()
            .map_err(|e| {
                if e == Errno::EWOULDBLOCK {
                    Errno::EBUSY
                } else {
                    e
                }
            })?;
        self.header = Header::read(&self.device, self.locking, Repair::Safe)?;
        Ok(lock)
    }

    /// `reencrypt_init()` for an encryption that begins at the end, with a header at the beginning in the end: moves the first piece of the
    /// data out of the way, and says so in the header, which is somewhere else until then.
    pub fn begin_encryption(
        &mut self,
        data: &Rc<Device>,
        slot: u32,
        passphrase: &[u8],
        sector_size: u32,
        shift: u64,
        pbkdf: &Pbkdf,
    ) -> Result {
        if self.metadata().reencryption() != Status::None {
            log_error!("LUKS2 reencryption already initialized in metadata.");
            return Err(Errno::EBUSY);
        }
        self.move_out_of_the_way(data, slot, passphrase, sector_size, shift, pbkdf)
            .inspect_err(|_e| {
                log_error!("Failed to initialize LUKS2 reencryption in metadata.");
            })
    }

    fn move_out_of_the_way(
        &mut self,
        data: &Rc<Device>,
        slot: u32,
        passphrase: &[u8],
        sector_size: u32,
        shift: u64,
        pbkdf: &Pbkdf,
    ) -> Result {
        if !(512..=4096).contains(&sector_size) || !sector_size.is_power_of_two() {
            log_error!("Unsupported encryption sector size.");
            return Err(Errno::EINVAL);
        }
        let opened = self.open(slot.cast_signed(), passphrase, false)?;
        let cipher = self.cipher().ok_or(Errno::EINVAL)?.to_owned();
        let spec = cipher::parse(&cipher).ok_or(Errno::EINVAL)?;
        // Whatever can fail should do so before anything has moved.
        Storage::open_for_data(
            data,
            0,
            sector_size.into(),
            Encryption {
                cipher: &spec,
                key: &opened.key,
                sector_size,
            },
        )?;

        let begin = self.metadata().data_offset();
        device::check_size(data, begin, true)?;
        let device_size = data.size()? - begin;
        let too_small = || {
            log_error!("Device {} is too small.", data.path());
            Errno::EINVAL
        };
        if shift < begin || shift == 0 || !shift.is_multiple_of(sector_size.into()) {
            log_error!(
                "Data shift ({} sectors) is less than future data offset ({} sectors), or not aligned to it.",
                shift / SECTOR_SIZE,
                begin / SECTOR_SIZE
            );
            return Err(Errno::EINVAL);
        }
        let data_size = device_size
            .checked_sub(shift)
            .filter(|s| *s != 0)
            .ok_or_else(too_small)?;
        if !data_size.is_multiple_of(sector_size.into()) {
            log_error!(
                "Data device is not aligned to encryption sector size ({sector_size} bytes)."
            );
            return Err(Errno::EINVAL);
        }

        let mut next = self.header.clone();
        let m = &mut next.metadata;
        let slot = m.free_slot().ok_or_else(|| {
            log_error!("All key slots full.");
            Errno::EINVAL
        })?;
        let first = data_size.min(shift);
        let moved = linear(device_size, first);
        let mut segments = vec![moved.clone()];
        if data_size > shift {
            segments.push(linear(shift, data_size - shift));
        }
        let mut new = json!({
            "type": "crypt",
            "offset": begin.to_string(),
            "size": "dynamic",
            "iv_tweak": "0",
            "encryption": cipher,
            "sector_size": sector_size,
        });
        new["flags"] = json!([NEW]);
        m.assign(opened.digest, "segments", 0, false)?;
        m.section_mut("segments")?.clear();
        segments.push(with_flag(moved, MOVED));
        segments.push(with_flag(linear(0, data_size), OLD));
        let last = segments.len() as u32;
        segments.push(new);
        for (segment, id) in segments.into_iter().zip(0..) {
            m.insert("segments", id, segment)?;
        }
        m.assign(opened.digest, "segments", last, true)?;

        let Area { offset, size } = find_area(m, 1).ok_or(Errno::EINVAL)?;
        let description = json!({
            "area": {
                "offset": offset.to_string(),
                "size": size.to_string(),
                "type": "datashift",
                "shift_size": shift.to_string(),
            },
            "type": "reencrypt",
            "key_size": 1,
            "mode": "encrypt",
            "direction": "backward",
            "priority": 0,
        });
        m.insert("keyslots", slot, description)?;
        let keys = [(opened.digest, opened.key)];
        let verified = verification_data(m, &keys, VERSION).ok_or(Errno::EINVAL)?;
        let digest = create_digest(m, &verified, pbkdf)?;
        m.assign(digest, "keyslots", slot, true)?;
        m.set_requirement(Requirements::ONLINE_REENCRYPT, Some(VERSION))?;

        // Nothing may move before it is sure that there can be a header about it.
        next.check(&self.device)?;
        let _lock = self.write_lock()?;
        let fd = open_exclusively(data, OFlag::O_RDWR).map_err(|_e| Errno::EINVAL)?;
        let mut buffer = Erased::from(vec![0; usize::try_from(first).map_err(|_e| Errno::ENOMEM)?]);
        data.read_at(&mut buffer, 0)?;
        log_debug!("Going to write {first} bytes read at offset 0 to new offset {device_size}");
        write_at(fd.as_fd(), &buffer, device_size)?;
        nix::unistd::fsync(&fd)?;
        // This is the first and only write to the header here.
        self.write(next)
    }

    /// `reencrypt_load_by_keyslot_context()`: checks that an encryption as from [`Self::begin_encryption()`] can go on.
    pub fn resume_encryption(
        &mut self,
        data: &Device,
        slot: u32,
        passphrase: &[u8],
        shift: u64,
    ) -> Result<Progress> {
        if self.metadata().reencryption() == Status::None {
            // libcryptsetup would begin with one here.
            log_error!("Failed to initialize LUKS2 reencryption in metadata.");
            return Err(Errno::EINVAL);
        }
        let lock = self.lock_reencryption().inspect_err(|e| {
            if *e == Errno::EBUSY {
                log_error!("Reencryption process is already running.");
            }
        })?;
        let m = self.metadata();
        if m.reencryption() != Status::Clean {
            log_error!("Cannot proceed with reencryption. Run reencryption recovery first.");
            return Err(Errno::EINVAL);
        }
        let (_, description) = m.reencryption_slot().ok_or(Errno::EINVAL)?;
        let is = |name, value| json::string(description, name) == Ok(value);
        let area = json::object(description, "area").map_err(|_e| Errno::EINVAL)?;
        let ours = is("mode", "encrypt")
            && is("direction", "backward")
            && json::string(area, "type") == Ok("datashift")
            && m.segment_by_flag(MOVED).is_some()
            && m.shift() == shift;
        if !ours {
            log_error!("Only an encryption that moves the data can go on here.");
            return Err(Errno::ENOTSUP);
        }
        let (size, dynamic) = m.data_size();
        if dynamic || data.size()? < size + shift || data.size()? < m.data_offset() {
            log_error!("Device {} is too small.", data.path());
            return Err(Errno::EINVAL);
        }
        let opened = self.open(slot.cast_signed(), passphrase, false)?;
        let in_use = open_exclusively(data, OFlag::O_RDONLY)?;
        let keys = [(opened.digest, opened.key)];
        self.verify_reencryption(&keys)?;
        let [(_, key)] = keys;
        Ok(Progress {
            key,
            _in_use: in_use,
            _lock: lock,
        })
    }

    /// `crypt_reencrypt_run()`: encrypts everything that is left.
    pub fn encrypt(&mut self, data: &Rc<Device>, p: &Progress) -> Result {
        let m = self.metadata();
        let shift = m.shift();
        let begin = m.data_offset();
        let new = m
            .segment_by_flag(NEW)
            .map(|(_, s)| (s.cipher(), s.sector_size()));
        let (cipher, sector_size) = new.ok_or(Errno::EINVAL)?;
        let spec = cipher.and_then(cipher::parse).ok_or(Errno::EINVAL)?;
        let moved = m.segment_by_flag(MOVED).ok_or(Errno::EINVAL)?.1;
        let moved = (moved.offset(), moved.size().unwrap_or_default());
        let size = data.size()?.checked_sub(begin).ok_or(Errno::EINVAL)?;
        let whole = size - size % u64::from(sector_size);
        let storage = Storage::open_for_data(
            data,
            begin,
            whole,
            Encryption {
                cipher: &spec,
                key: &p.key,
                sector_size,
            },
        )?;
        let mut buffer = Erased::from(vec![0; usize::try_from(shift).map_err(|_e| Errno::ENOMEM)?]);
        while let Some(piece) = next_piece(self.metadata(), shift) {
            let piece = Piece {
                size: piece.size.min(size.saturating_sub(piece.offset)),
                ..piece
            };
            log_debug!("Encrypting {} bytes from {} on.", piece.size, piece.offset);
            let from = if piece.offset == 0 {
                moved.0
            } else {
                piece.offset
            };
            let buffer = &mut buffer[..piece.size as usize];
            data.read_at(buffer, from).inspect_err(|_e| {
                log_error!("Failed to read hotzone area starting at {}.", piece.offset);
            })?;
            self.mark(piece, true).inspect_err(|_e| {
                log_error!("Failed to write reencryption resilience metadata.");
            })?;
            storage.write(buffer, piece.offset).inspect_err(|_e| {
                log_error!("Failed to write hotzone area starting at {}.", piece.offset);
            })?;
            self.mark(piece, false).inspect_err(|_e| {
                log_error!(
                    "Failed to update metadata after current reencryption hotzone completed."
                );
            })?;
        }
        self.finish(data, moved)
    }

    /// `reencrypt_make_hot_segments_encrypt_shift()` and `_enc_create_segments_shift_after()`: what the volume consists of while a piece is
    /// being encrypted, and afterwards
    fn mark(&mut self, piece: Piece, hot: bool) -> Result {
        let mut next = self.header.clone();
        let m = &mut next.metadata;
        let begin = m.data_offset();
        let new = m.segment_by_flag(NEW).ok_or(Errno::EINVAL)?.1;
        let mut active = Vec::new();
        for (_, s) in m.segments() {
            active.push(Value::Object(s.0.clone()));
        }
        if hot {
            let last = active
                .iter()
                .rposition(|s| s["type"] == "linear")
                .ok_or(Errno::EINVAL)?;
            let size = json::decimal(active[last]["size"].as_str().unwrap_or_default());
            let piece_now = with_flag(encrypted(new, begin, piece.offset, Some(piece.size)), HOT);
            match size.unwrap_or_default().checked_sub(piece.size) {
                Some(rest) if rest != 0 => {
                    active[last]["size"] = Value::from(rest.to_string());
                    active.insert(last + 1, piece_now);
                }
                _ => active[last] = piece_now,
            }
        } else {
            let at = active
                .iter()
                .position(|s| s["flags"][0] == HOT)
                .ok_or(Errno::EINVAL)?;
            // It grows together with what is behind it. When all are encrypted, that is as large as the device.
            let behind = active
                .get(at + 1)
                .and_then(|s| json::decimal(s["size"].as_str()?));
            active.truncate(at);
            let size = piece.size + behind.unwrap_or_default();
            active.push(encrypted(
                new,
                begin,
                piece.offset,
                (at != 0).then_some(size),
            ));
        }
        set_segments(m, active)?;
        let _lock = self.write_lock()?;
        self.write(next)
    }

    /// `reencrypt_teardown_ok()`: it is a volume like any other now.
    fn finish(&mut self, data: &Device, moved: (u64, u64)) -> Result {
        let mut next = self.header.clone();
        let m = &mut next.metadata;
        let slots = m.data_offset().saturating_sub(2 * m.metadata_size());
        let slots = slots.min(KEYSLOTS_SIZE_MAX) & !4095;
        m.section_mut("config")?
            .insert("keyslots_size".to_owned(), Value::from(slots.to_string()));
        let digest = m.reencryption_digests()[1].ok_or(Errno::EINVAL)?;
        let done = m
            .segment(0)
            .map(|s| Value::Object(s.0.clone()))
            .ok_or(Errno::EINVAL)?;
        for segment in 1..m.section("segments").map_or(0, Object::len) as u32 {
            m.assign(digest, "segments", segment, false)?;
        }
        m.section_mut("segments")?.clear();
        m.insert("segments", 0, done)?;
        m.set_requirement(Requirements::ONLINE_REENCRYPT, None)?;
        let (slot, _) = m.reencryption_slot().ok_or(Errno::EINVAL)?;
        let area = m.area(slot).ok_or(Errno::EINVAL)?;
        m.remove_slot(slot)?;
        next.check(&self.device)?;
        // The first piece of the data is still there as it was.
        wipe_random(data, moved.0, moved.1).inspect_err(|_e| {
            log_error!("Failed to wipe unused data device area.");
        })?;
        let _lock = self.write_lock()?;
        device::wipe_secret(&self.device, area.offset, area.size)?;
        self.write(next)
    }

    /// `LUKS2_assembly_multisegment_dmd()`: a table with all parts of the volume as it is now
    pub fn moving_targets(
        &self,
        data: &Device,
        keys: &[(u32, CryptKey)],
        flags: u32,
    ) -> Result<(Vec<Target>, Usable)> {
        let m = self.metadata();
        let begin = m.moving_data_offset() / SECTOR_SIZE;
        let usable = data.usable(flags & CRYPT_ACTIVATE_SHARED == 0, begin, None)?;
        let device = data.number()?;
        let mut targets = Vec::new();
        let mut start = 0;
        for (id, s) in m.segments() {
            let left = usable.size.checked_sub(start).ok_or(Errno::EINVAL)?;
            let size = s.size().map_or(left, |s| s / SECTOR_SIZE);
            if size == 0 || size > left {
                log_error!("Device {} is too small.", data.path());
                return Err(Errno::EINVAL);
            }
            targets.push(match s.kind() {
                "linear" => {
                    let t = linear_target(size, &device, s.offset() / SECTOR_SIZE);
                    Target { start, ..t }
                }
                "crypt" => {
                    let digest = m.digest_of("segments", id);
                    let key = keys.iter().find(|(d, _)| Some(*d) == digest);
                    let (_, key) = key.ok_or_else(|| {
                        log_error!("Missing key for dm-crypt segment {id}");
                        Errno::EINVAL
                    })?;
                    // A cipher that does nothing takes no key.
                    let name = s.cipher().unwrap_or_default();
                    let is_null = cipher::parse(name).is_some_and(|c| c.is_null());
                    let key = if is_null {
                        CryptKey::Inline(Erased::default())
                    } else {
                        key.clone()
                    };
                    let table = CryptTable {
                        cipher: name.to_owned(),
                        key,
                        iv_offset: s.iv_tweak(),
                        device: device.clone(),
                        offset: s.offset() / SECTOR_SIZE,
                        flags,
                        sector_size: s.sector_size(),
                        large_iv: false,
                        integrity: None,
                    };
                    table.target(start, size)
                }
                _ => return Err(Errno::EINVAL),
            });
            start += size;
        }
        Ok((targets, usable))
    }

    /// The keys for all that a volume consists of while it is being reencrypted, by their digests. Each is the one that `open` gives for it.
    pub fn reencryption_keys(
        &self,
        mut open: impl FnMut(&Self, u32, u32) -> Result<Erased>,
    ) -> Result<Vec<(u32, Erased)>> {
        let m = self.metadata();
        let mut keys: Vec<(u32, Erased)> = Vec::new();
        for flag in [OLD, NEW] {
            let (segment, _) = m.segment_by_flag(flag).ok_or(Errno::EINVAL)?;
            let Some(digest) = m.digest_of("segments", segment) else {
                continue;
            };
            if keys.iter().any(|(d, _)| *d == digest) {
                continue;
            }
            let key = open(self, segment, digest)?;
            verify_digest(m, digest, &key)?;
            keys.push((digest, key));
        }
        Ok(keys)
    }
}

#[cfg(test)]
#[path = "../tests/luks2_reencrypt.rs"]
mod tests;
