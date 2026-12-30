//! What all volumes of dm-crypt have in common, whatever kind of header they come from: activating them with a key, resizing, suspending
//! and removing them.

use std::rc::Rc;

use nix::sys::stat::{major, minor};
use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error, log_info};

use crate::cipher::CipherSpec;
use crate::device::{self, Device, SECTOR_SIZE};
use crate::dm::{DM_DIR, Dm, Info, Remove, TableFlags, Target, check_name, node};
use crate::integrity::{self, Below, Integrity, Superblock};
use crate::keyring::{self, ThreadKeyring};
use crate::params::*;
use crate::table::{CryptIntegrity, CryptKey, CryptTable, IntegrityTable};

/// The device below one with tags
pub const INTEGRITY_SUFFIX: &str = "_dif";

pub fn dm() -> Result<Dm> {
    Dm::open().map_err(|e| {
        if e == Errno::EACCES || e == Errno::EPERM {
            log_error!("Only root can use the device mapper.");
        } else {
            log_error!("There is no device mapper. The kernel has it in the module dm_mod.");
        }
        log_debug_errno!(e, "Failed to open {DM_DIR}/control");
        Errno::ENOTSUP
    })
}

/// What the kernel knows a volume by, besides its name. The type is in it, so that one can tell later what it is.
pub fn dm_uuid(kind: &str, uuid: Option<&str>, name: &str) -> String {
    let id = match uuid {
        Some(uuid) => format!("{}-", uuid.replace('-', "")),
        None => String::new(),
    };
    let mut s = format!("CRYPT-{kind}-{id}{name}");
    if s.len() > 128 {
        log_error!("DM-UUID for device {name} was truncated.");
    }
    let mut end = s.len().min(128);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    s
}

pub fn check_free(dm: &Dm, name: &str) -> Result {
    if let Err(e) = check_name(name) {
        if !name.contains('/') {
            log_error!("Cannot use device {name}, name is invalid or still in use.");
        }
        return Err(e);
    }
    if dm.status(name)?.is_some() {
        log_error!("Device {name} already exists.");
        return Err(Errno::EEXIST);
    }
    Ok(())
}

/// Makes a device that reads as far ahead as the one below it.
pub fn create_device(
    dm: &Dm,
    name: &str,
    uuid: &str,
    targets: &[Target],
    below: &Device,
    flags: TableFlags,
) -> Result {
    let read_ahead = below.read_ahead();
    dm.create(name, uuid, targets, flags)?;
    if let Some(read_ahead) = read_ahead
        && let Ok(device) = Device::new(&node(name))
    {
        device.at_least_read_ahead(read_ahead);
    }
    Ok(())
}

/// Tags in addition to the encryption
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tags {
    /// `hmac(sha256)`, `aead` or `none`
    pub kind: String,
    /// If it is not the default for this kind
    pub key_size: Option<u32>,
    /// The disk has room for them with each of its sectors, so that dm-integrity is not needed.
    pub inline: bool,
}

/// One volume, as its header describes it.
pub struct Mapping<'a> {
    /// `LUKS2` for example, for the UUID of the device
    pub kind: &'a str,
    pub uuid: Option<&'a str>,
    pub cipher: &'a CipherSpec,
    pub iv_offset: u64,
    /// In sectors of 512 bytes, and so is the size
    pub offset: u64,
    /// `None` for all that there is
    pub size: Option<u64>,
    pub sector_size: u32,
    pub large_iv: bool,
    pub tags: Option<Tags>,
    /// The name that the volume key gets in the kernel's keyring, `None` if it is to be in the table.
    pub key_description: Option<String>,
}

/// Loads the volume key for a table that refers to it by its name. Falls back to a table with the key in it if the kernel has no
/// keyrings.
pub fn table_key(
    keyring: &mut Option<ThreadKeyring>,
    uuid: Option<&str>,
    description: Option<&str>,
    key: &[u8],
) -> Result<CryptKey> {
    let Some(description) = description.filter(|_| !key.is_empty() && keyring::is_supported())
    else {
        return Ok(CryptKey::Inline(Erased::from(key.to_vec())));
    };
    let ring = match keyring {
        Some(ring) => ring,
        None => keyring.insert(ThreadKeyring::new(uuid).map_err(|e| {
            log_error!("Failed to load key in kernel keyring.");
            log_debug_errno!(e, "Failed to make a keyring");
            Errno::EINVAL
        })?),
    };
    ring.load("logon", description, key).map_err(|_e| {
        log_error!("Failed to load key in kernel keyring.");
        Errno::EINVAL
    })?;
    Ok(CryptKey::Keyring {
        size: key.len(),
        kind: "logon".to_owned(),
        description: description.to_owned(),
    })
}

/// The cipher in the table, and what it says about tags. The kernel's own way to write a cipher with authentication is the only one
/// that works for all of them.
fn cipher_with_tags(cipher: &CipherSpec, tags: &Tags) -> Result<(String, CryptIntegrity)> {
    let tag_size = integrity::tag_size(Some(&tags.kind), &cipher.name, &cipher.mode);
    let integrity = |kind: &str| CryptIntegrity {
        kind: kind.to_owned(),
        tag_size,
        key_size: tags.key_size,
    };
    if tags.kind == "none" {
        return Ok((cipher.to_string(), integrity("none")));
    }
    if cipher.name.starts_with("capi:") {
        return Ok((cipher.to_string(), integrity("aead")));
    }
    let (mode, iv) = cipher.mode.split_once('-').unwrap_or(("", &cipher.mode));
    let algorithm = if mode.is_empty() {
        cipher.name.clone()
    } else {
        format!("{mode}({})", cipher.name)
    };
    let algorithm = match tags.kind.as_str() {
        "aead" => algorithm,
        "poly1305" => format!("rfc7539({algorithm},poly1305)"),
        hmac if hmac.starts_with("hmac(") => format!("authenc({hmac},{algorithm})"),
        other => {
            log_error!("The volume has tags of the kind {other}, which is not known here.");
            return Err(Errno::ENOTSUP);
        }
    };
    Ok((format!("capi:{algorithm}-{iv}"), integrity("aead")))
}

/// The parameters of dm-integrity below a volume with tags
fn integrity_below(m: &Mapping<'_>, tags: &Tags) -> Integrity {
    Integrity {
        algorithm: None,
        tag_size: integrity::tag_size(Some(&tags.kind), &m.cipher.name, &m.cipher.mode),
        sector_size: m.sector_size,
        journal_watermark: 0,
        journal_commit_time: 0,
    }
}

/// Makes the superblock for the tags. `size` as in [`Integrity::format()`].
pub fn format_integrity(m: &Mapping<'_>, data: &Device, size: Option<u64>) -> Result {
    let Some(tags) = &m.tags else {
        return Ok(());
    };
    data.make_block()?;
    let below = Below {
        device: data,
        offset: m.offset,
    };
    integrity_below(m, tags).format(&dm()?, &below, size)
}

/// Sets up dm-integrity under the name of the volume with a suffix, and returns its device.
fn activate_integrity(
    dm: &Dm,
    name: &str,
    m: &Mapping<'_>,
    tags: &Tags,
    data: &Device,
    flags: u32,
) -> Result<Rc<Device>> {
    let below = Below {
        device: data,
        offset: m.offset,
    };
    let superblock = Superblock::read(data, m.offset)?;
    let name = format!("{name}{INTEGRITY_SUFFIX}");
    check_free(dm, &name)?;
    let usable = data.usable(true, m.offset, None)?;
    // The journal is this device's business, the rest the other one's.
    let own =
        CRYPT_ACTIVATE_NO_JOURNAL | CRYPT_ACTIVATE_NO_JOURNAL_BITMAP | CRYPT_ACTIVATE_RECOVERY;
    let table = integrity_below(m, tags).table(&below, &[], Some(&superblock), flags & own)?;
    let table_flags = TableFlags {
        readonly: usable.readonly || flags & CRYPT_ACTIVATE_READONLY != 0,
        private: true,
    };
    create_device(
        dm,
        &name,
        &dm_uuid("SUBDEV", m.uuid, &name),
        &[table.target(superblock.data_sectors)],
        data,
        table_flags,
    )?;
    Device::new(&node(&name))
}

/// Sets up a volume. The key is the right one, whoever calls this has checked it.
pub fn activate(
    name: &str,
    m: &Mapping<'_>,
    data: &Device,
    key: &[u8],
    flags: u32,
    keyring: &mut Option<ThreadKeyring>,
) -> Result {
    let dm = dm()?;
    check_free(&dm, name)?;
    data.set_loop_block_size(m.sector_size);
    data.make_block()?;
    let key = table_key(keyring, m.uuid, m.key_description.as_deref(), key)?;
    let table_flags = |readonly| TableFlags {
        readonly: readonly || flags & CRYPT_ACTIVATE_READONLY != 0,
        private: flags & CRYPT_ACTIVATE_PRIVATE != 0,
    };
    let mut table = CryptTable {
        cipher: m.cipher.to_string(),
        key,
        iv_offset: m.iv_offset,
        device: data.number()?,
        offset: m.offset,
        flags,
        sector_size: m.sector_size,
        large_iv: m.large_iv,
        integrity: None,
    };
    let uuid = dm_uuid(m.kind, m.uuid, name);
    if let Some(tags) = &m.tags {
        let (cipher, integrity) = cipher_with_tags(m.cipher, tags)?;
        table.cipher = cipher;
        table.integrity = Some(integrity);
    }
    let Some(tags) = m.tags.as_ref().filter(|t| !t.inline) else {
        let usable = data.usable(flags & CRYPT_ACTIVATE_SHARED == 0, m.offset, m.size)?;
        check_sectors(data, usable.size, m.sector_size)?;
        let target = table.target(0, usable.size);
        return create_device(
            &dm,
            name,
            &uuid,
            &[target],
            data,
            table_flags(usable.readonly),
        )
        .map_err(|e| unsupported(&dm, e));
    };

    let below = activate_integrity(&dm, name, m, tags, data, flags)?;
    let r = below.usable(true, 0, None).and_then(|usable| {
        table.device = below.number()?;
        table.offset = 0;
        let target = table.target(0, usable.size);
        create_device(
            &dm,
            name,
            &uuid,
            &[target],
            &below,
            table_flags(usable.readonly),
        )
        .map_err(|e| unsupported(&dm, e))
    });
    if r.is_err() {
        let _ = dm.remove(&format!("{name}{INTEGRITY_SUFFIX}"), Remove::default());
    }
    r
}

fn check_sectors(data: &Device, size: u64, sector_size: u32) -> Result {
    if !(size * SECTOR_SIZE).is_multiple_of(sector_size.into()) {
        log_debug!("{} has {size} sectors.", data.path());
        log_error!("Device size is not aligned to requested sector size.");
        return Err(Errno::EINVAL);
    }
    Ok(())
}

fn unsupported(dm: &Dm, e: Errno) -> Errno {
    if dm.target_version("crypt").is_none() {
        log_error!("The kernel has no dm-crypt.");
        return Errno::ENOTSUP;
    }
    e
}

/// Some have the node of a volume where its name is meant, `/dev/mapper/NAME` or `/dev/dm-0`.
pub fn name_of(name: &str) -> String {
    let in_directory = name.strip_prefix(DM_DIR).and_then(|n| n.strip_prefix('/'));
    if let Some(name) = in_directory {
        return name.to_owned();
    }
    let of_node = || device::devnum_of(name).ok().and_then(name_of_devnum);
    name.contains('/')
        .then(of_node)
        .flatten()
        .unwrap_or_else(|| name.to_owned())
}

fn name_of_devnum(d: libc::dev_t) -> Option<String> {
    let path = format!("/sys/dev/block/{}:{}/dm/name", major(d), minor(d));
    sd_basic::fileio::read_one_line_file(&path).ok()
}

/// An active volume of dm-crypt, `None` if there is none.
fn active(dm: &Dm, name: &str) -> Result<Option<Info>> {
    let Some(info) = dm.table(name)? else {
        return Ok(None);
    };
    let table = info.targets.first().and_then(CryptTable::parse);
    if table.is_none() {
        return Err(Errno::ENOTSUP);
    }
    Ok(Some(info))
}

/// The device of dm-integrity right below, if there is one.
pub fn integrity_name(dm: &Dm, name: &str) -> Option<String> {
    let info = dm.table(name).ok()??;
    let table = info.targets.first().and_then(CryptTable::parse)?;
    table.integrity.filter(|i| i.tag_size > 0)?;
    let below = format!("{name}{INTEGRITY_SUFFIX}");
    let found = dm.table(&below).ok()??;
    let number = Device::new(&node(&below)).ok()?.number().ok()?;
    let is_one = found
        .targets
        .first()
        .and_then(IntegrityTable::parse)
        .is_some();
    (is_one && number == table.device).then_some(below)
}

/// The path of a device that a table has as `7:0`. It may have no node.
pub fn path_of_number(number: &str) -> Result<String> {
    use sd_basic::devnum_util::{
        device_path_make_canonical, device_path_make_major_minor, parse_devnum,
    };
    let devnum = parse_devnum(number)?;
    // People know one of the device mapper by its name, and not as /dev/dm-0.
    if let Some(path) = name_of_devnum(devnum).map(|n| node(&n))
        && device::devnum_of(&path) == Ok(devnum)
    {
        return Ok(path);
    }
    device_path_make_canonical(libc::S_IFBLK, devnum)
        .or_else(|_e| device_path_make_major_minor(libc::S_IFBLK, devnum))
}

/// Whether there is a node for a device that a table has as `7:0`.
pub fn has_node(number: &str) -> bool {
    std::path::Path::new(&format!("/dev/block/{number}")).exists()
}

/// Says that a device below an active volume is not there, which is no reason to do nothing.
pub fn report_missing(name: &str, target: &Target) {
    let is_number = |f: &&str| {
        f.split_once(':').is_some_and(|(a, b)| {
            [a, b]
                .iter()
                .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
    };
    let mut fields = target.text().unwrap_or_default().split_ascii_whitespace();
    if fields.any(|f| is_number(&f) && !has_node(f)) {
        log_info!("Underlying device for crypt device {name} disappeared.");
    }
}

/// `crypt_deactivate_by_name()`, with the devices below that belong to it.
pub fn deactivate(name: &str, flags: u32) -> Result {
    log_debug!("Deactivating volume {name}.");
    let dm = dm()?;
    let Some(info) = dm.table(name)? else {
        log_error!("Device {name} is not active.");
        return Err(Errno::ENODEV);
    };
    for target in info.targets.iter().take(1) {
        report_missing(name, target);
    }
    let how = Remove {
        deferred: flags & CRYPT_DEACTIVATE_DEFERRED != 0,
        force: flags & CRYPT_DEACTIVATE_FORCE != 0,
    };
    let mut below: Vec<String> = integrity_name(&dm, name).into_iter().collect();
    below.extend(chain_names(&dm, name)?);
    dm.remove(name, how).inspect_err(|e| {
        if *e == Errno::EBUSY {
            log_error!("Device {name} is still in use.");
        }
    })?;
    below.iter().try_for_each(|b| dm.remove(b, how))
}

/// The devices of a volume with several ciphers, without the uppermost one, which has the name of the volume.
pub fn chain_names(dm: &Dm, name: &str) -> Result<Vec<String>> {
    let is_one = |uuid: &str| uuid.starts_with(&format!("CRYPT-SUBDEV-{name}"));
    let volume = dm
        .status(name)?
        .is_some_and(|i| i.uuid.starts_with("CRYPT-TCRYPT-"));
    let mut names = Vec::new();
    for i in 1..=2 {
        let below = format!("{name}_{i}");
        if volume && dm.status(&below)?.is_some_and(|i| is_one(&i.uuid)) {
            names.push(below);
        }
    }
    Ok(names)
}

/// The data blocks from now on, and the kernel forgets the key.
pub fn suspend(name: &str) -> Result {
    log_debug!("Suspending volume {name}.");
    let dm = dm()?;
    let info = active(&dm, name)?.ok_or_else(|| {
        log_error!("Volume {name} is not active.");
        Errno::EINVAL
    })?;
    if info.suspended {
        return Err(Errno::EINVAL);
    }
    let below = integrity_name(&dm, name);
    dm.suspend(name, false)
        .and_then(|()| dm.message(name, b"key wipe"))
        .map_err(|e| {
            log_error!("Could not suspend {name}.");
            log_debug_errno!(e, "Failed to suspend {name}");
            let _ = dm.resume(name, TableFlags::default());
            if e == Errno::EINVAL {
                Errno::ENOTSUP
            } else {
                e
            }
        })?;
    match below {
        Some(below) => dm.suspend(&below, false),
        None => Ok(()),
    }
}

/// Gives a suspended volume its key again. The caller has checked that it is the right one.
pub fn resume(
    name: &str,
    uuid: Option<&str>,
    description: Option<&str>,
    key: &[u8],
    keyring: &mut Option<ThreadKeyring>,
) -> Result {
    log_debug!("Resuming volume {name}.");
    let dm = dm()?;
    let info = active(&dm, name)?.ok_or(Errno::ENODEV)?;
    if !info.suspended {
        log_error!("Volume {name} is not suspended.");
        return Err(Errno::EINVAL);
    }
    let key = table_key(keyring, uuid, description, key)?;
    if let Some(below) = integrity_name(&dm, name) {
        dm.resume(&below, TableFlags::default())?;
    }
    let mut message = Vec::with_capacity(16 + 2 * key.size().max(64) + 128);
    message.extend_from_slice(b"key set ");
    key.append(&mut message);
    dm.message(name, &Erased::from(message))
        .and_then(|()| {
            let flags = TableFlags {
                readonly: info.readonly,
                private: false,
            };
            dm.resume(name, flags)
        })
        .map_err(|e| {
            log_error!("Could not resume {name}.");
            log_debug_errno!(e, "Failed to resume {name}");
            Errno::EINVAL
        })
}

/// Gives an active volume another size in sectors, or that of the device below for `None`. A table with the key in it keeps it, one that
/// refers to a key needs that key in a keyring: `EPERM` if it is not there, unless `loaded` says that it was put there.
pub fn resize(name: &str, size: Option<u64>, data: &Device, loaded: bool) -> Result {
    let name = &name_of(name);
    let dm = dm()?;
    if name.contains('/') {
        log_error!("Device {name} not found");
        log_error!("Device {name} is not active.");
        return Err(Errno::EINVAL);
    }
    let Some(info) = dm.table(name)? else {
        log_error!("device-mapper: table ioctl on {name}  failed: No such device or address");
        log_error!("Device {name} is not active.");
        return Err(Errno::EINVAL);
    };
    let table = info.targets.first().and_then(CryptTable::parse);
    let table = table.ok_or(Errno::ENOTSUP)?;
    if table.integrity.is_some() {
        log_error!("Resize of LUKS2 device with integrity protection is not supported.");
        return Err(Errno::ENOTSUP);
    }
    if let CryptKey::Keyring {
        kind, description, ..
    } = &table.key
        && !loaded
        && keyring::request_key(kind, description).is_err()
    {
        return Err(Errno::EPERM);
    }
    if info.targets.len() != 1 {
        log_error!("{name} has a table that cannot be given another size.");
        return Err(Errno::ENOTSUP);
    }
    data.refresh_loop_size();
    let usable = data.usable(false, table.offset, size)?;
    check_sectors(data, usable.size, table.sector_size)?;
    let old = info.targets[0].size;
    if usable.size == old {
        log_debug!("{name} has {old} sectors already.");
        return Ok(());
    }
    let flags = TableFlags {
        readonly: info.readonly,
        private: false,
    };
    // Nothing can be lost at the end if there is more of it.
    let grows = usable.size > old;
    dm.reload(name, &[table.target(0, usable.size)], flags, grows)
}

/// What a device of the device mapper is stacked on, if it is one with a single target.
pub fn device_below(device: &Device) -> Option<Rc<Device>> {
    let name = name_of_devnum(device.devnum().ok()?)?;
    let info = Dm::open().ok()?.table(&name).ok()??;
    let table = info.targets.first().and_then(IntegrityTable::parse)?;
    Device::new(&path_of_number(&table.device).ok()?).ok()
}
