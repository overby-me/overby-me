//! The part of dissect-image.c that finds out what is in an image.

use std::cmp::Ordering;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::rc::Rc;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, fstat, major, minor};
use nix::sys::uio::pread;
use sd_basic::architecture::{ARCHITECTURE_SECONDARY, Architecture, native_architecture};
use sd_basic::env_util::secure_getenv;
use sd_basic::fd_util::{fd_get_diskseq, fd_get_path};
use sd_basic::gpt::{
    PartitionDesignator, SD_GPT_FLAG_GROWFS, SD_GPT_FLAG_LEGACY_BIOS_BOOTABLE, SD_GPT_FLAG_NO_AUTO,
    SD_GPT_FLAG_NO_BLOCK_IO_PROTOCOL, SD_GPT_FLAG_READ_ONLY, SD_GPT_FLAG_REQUIRED_PARTITION,
    SD_GPT_LINUX_GENERIC, SD_GPT_VAR, gpt_partition_type_from_uuid, partition_designator_is_verity,
    partition_designator_is_versioned, partition_verity_hash_of, partition_verity_sig_of,
    partition_verity_to_data,
};
use sd_basic::hexdecoct::hexmem;
use sd_basic::id128::{Id128, sd_id128_get_machine_app_specific};
use sd_basic::image_policy::{
    ImagePolicy, PartitionPolicyFlags as F, image_policy_get_exhaustively,
    partition_policy_determine_fstype, partition_policy_flags_to_string,
};
use sd_basic::mount_options::{MountOptions, mount_options_from_designator};
use sd_basic::mountpoint_util::fstype_is_ro;
use sd_basic::os_util::image_name_is_valid;
use sd_basic::path_util::path_extract_filename;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::stat_util::{stat_verify_block, stat_verify_regular};
use sd_basic::string_util::strverscmp_improved;
use sd_basic::{Errno, Result};
use sd_blkid::{Filter, Partition, PartitionFlags, Probe, SuperblockFlags};
use sd_device::Device;
use sd_varlink::json;

use super::{
    DissectImageFlags, DissectedImage, DissectedPartition, ImageFilter, VeritySettings,
    image_filter_test, verity_settings_data_covers,
};
use crate::blockdev_util::{
    BlockDeviceLookupFlags, block_device_add_partition, block_device_new_from_fd,
    blockdev_flush_cache, blockdev_get_sector_size, blockdev_partscan_enabled_fd,
    partition_node_of,
};
use crate::dm_util::{dm_active_device, dm_node};
use crate::loop_util::LoopDevice;

use PartitionDesignator as P;

fn allowed_fstypes() -> Vec<String> {
    match secure_getenv("SYSTEMD_DISSECT_FILE_SYSTEMS") {
        Some(e) => e
            .split(':')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect(),
        None => ["btrfs", "erofs", "ext4", "f2fs", "squashfs", "vfat", "xfs"]
            .map(str::to_owned)
            .into(),
    }
}

/// Whether the driver of this file system is in good enough a state for images that are mounted without asking.
pub fn dissect_fstype_ok(fstype: &str) -> bool {
    if allowed_fstypes().iter().any(|t| t == fstype) {
        return true;
    }
    log_debug!(
        "File system type '{fstype}' is not allowed to be mounted as result of automatic dissection."
    );
    false
}

fn getenv_fstype(d: Option<P>) -> Option<String> {
    let d = d.filter(|d| !partition_designator_is_verity(*d) && *d != P::Swap)?;
    secure_getenv(&format!("SYSTEMD_DISSECT_FSTYPE_{d}").to_ascii_uppercase())
}

/// The part of `gpt_probe()` that is needed here: the size of the sectors that the header fits to. `ENOTUNIQ` if
/// there are several.
fn gpt_probe_sector_size(fd: BorrowedFd) -> Result<Option<u32>> {
    let mut sectors = [0; 2 * 4096];
    let le32 = |h: &[u8], at: usize| h[at..].first_chunk().map_or(0, |b| u32::from_le_bytes(*b));
    if pread(fd, &mut sectors, 0)? < sectors.len() {
        return Ok(None);
    }

    let mut found = None;
    for size in [512u32, 1024, 2048, 4096] {
        let h = &sectors[size as usize..][..92];
        let valid = &h[..8] == b"EFI PART"
            && le32(h, 8) == 0x0001_0000
            && (92..=4096).contains(&le32(h, 12))
            && h[24..32] == 1u64.to_le_bytes();
        if valid && found.replace(size).is_some() {
            return Err(Errno::ENOTUNIQ);
        }
    }
    Ok(found)
}

/// The sector size, and whether it was derived from a partition table rather than guessed.
pub fn probe_sector_size(fd: BorrowedFd) -> Result<(u32, bool)> {
    match gpt_probe_sector_size(fd) {
        Err(Errno::ENOTUNIQ) => {
            log_debug_errno_field!(
                Errno::ENOTUNIQ,
                "Detected valid partition table at offsets matching multiple sector sizes, refusing."
            );
            Err(Errno::ENOTUNIQ)
        }
        Err(e) => Err(e),
        Ok(None) => {
            log_debug!("Couldn't find any partition table to derive sector size of.");
            Ok((512, false))
        }
        Ok(Some(size)) => {
            log_debug!("Determined sector size {size} based on discovered partition table.");
            Ok((size, true))
        }
    }
}

/// Of a block device this takes the size that it has.
pub fn probe_sector_size_prefer_ioctl(fd: BorrowedFd) -> Result<(u32, bool)> {
    if stat_verify_block(&fstat(fd)?).is_ok() {
        return Ok((blockdev_get_sector_size(fd)?, true));
    }
    probe_sector_size(fd)
}

/// What the prober may find in partitions: what can be mounted, and what is dealt with otherwise.
fn set_probe_filter(b: &mut Probe) {
    let allowed = allowed_fstypes();
    let mut names: Vec<&str> = allowed.iter().map(String::as_str).collect();
    names.extend(["crypto_LUKS", "swap"]);
    b.filter_superblocks_type(Filter::OnlyIn, &names);
}

/// `None` if there is nothing known at that place, `EUCLEAN` if there is more than one thing. Needs one of `fd`
/// and `path`; `restrict_fstypes` limits it to what may be mounted automatically, so that `None` does not mean that the
/// place is empty.
pub fn probe_filesystem_full(
    fd: Option<BorrowedFd>,
    path: Option<&str>,
    offset: u64,
    size: u64,
    restrict_fstypes: bool,
) -> Result<Option<String>> {
    let own_fd: OwnedFd;
    let fd = match (fd, path) {
        (Some(fd), _) => fd,
        (None, Some(path)) => {
            let flags = OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC | OFlag::O_NOCTTY;
            own_fd = open(path, flags, Mode::empty())?;
            own_fd.as_fd()
        }
        (None, None) => return Err(Errno::EINVAL),
    };
    let own_path: String;
    let path = match path {
        Some(p) => p,
        None => {
            own_path = fd_get_path(fd)?;
            &own_path
        }
    };

    if size != 0 {
        // Something other than the start of the device is most likely a partition, and what was written to the
        // device of that partition cannot be seen here otherwise.
        if offset != 0
            && let Err(e) = blockdev_flush_cache(fd)
        {
            log_debug_errno!(e, "Failed to flush block device cache, ignoring");
        }
        let mut b = Probe::new(fd, offset, if size == u64::MAX { 0 } else { size })?;
        if restrict_fstypes {
            set_probe_filter(&mut b);
        }
        b.set_superblock_flags(SuperblockFlags::TYPE);
        let found = b.do_safeprobe().map_err(|e| {
            if e == Errno::EUCLEAN {
                log_debug!("Results ambiguous for partition {path}");
                e
            } else {
                log_debug_errno!(e, "Failed to probe partition {path}")
            }
        })?;
        if let Some(fstype) = found.then(|| b.lookup_text("TYPE")).flatten() {
            log_debug!("Probed fstype '{fstype}' on partition {path}.");
            return Ok(Some(fstype));
        }
    }
    log_debug!("No type detected on partition {path}");
    Ok(None)
}

/// `None` means that the device is empty as far as anybody knows.
pub fn probe_filesystem(path: &str) -> Result<Option<String>> {
    probe_filesystem_full(None, Some(path), 0, u64::MAX, false)
}

/// "gpt" or "dos" for example, `None` if there is no partition table. `EUCLEAN` if there are several file systems.
pub fn probe_partition_table(fd: BorrowedFd) -> Result<Option<String>> {
    let mut b = Probe::new(fd, 0, 0)?;
    b.enable_partitions(true);
    let found = b.do_safeprobe().map_err(|e| {
        if e == Errno::EUCLEAN {
            log_debug!("Partition table results ambiguous.");
            e
        } else {
            log_debug_errno!(e, "Failed to probe for partition table")
        }
    })?;
    let pttype = found.then(|| b.lookup_text("PTTYPE")).flatten();
    match &pttype {
        Some(t) => log_debug!("Probed partition table type '{t}'."),
        None => log_debug!("No partition table detected."),
    }
    Ok(pttype)
}

/// `ERFKILL` if the partition must not exist, `false` if it has to be ignored.
fn image_policy_may_use(policy: Option<&ImagePolicy>, designator: P) -> Result<bool> {
    let f = image_policy_get_exhaustively(policy, designator) & F::USE_MASK;
    if f == F::ABSENT {
        log_debug!(
            "Partition of designator '{designator}' exists, but not allowed by policy, refusing."
        );
        return Err(Errno::ERFKILL);
    }
    if f - F::ABSENT == F::UNUSED {
        log_debug!(
            "Partition of designator '{designator}' exists, and policy dictates to ignore it, doing so."
        );
        return Ok(false);
    }
    Ok(true)
}

pub(super) fn image_policy_check_protection(
    policy: Option<&ImagePolicy>,
    designator: P,
    found_flags: F,
) -> Result {
    let policy_flags = image_policy_get_exhaustively(policy, designator);
    if found_flags.intersects(policy_flags) {
        return Ok(());
    }
    log_debug!(
        "Partition {designator} discovered with policy '{}' but '{}' was required, refusing.",
        partition_policy_flags_to_string(found_flags, true),
        partition_policy_flags_to_string(policy_flags, true)
    );
    Err(Errno::ERFKILL)
}

/// Whether all segments of a LUKS2 volume have integrity protection. The metadata is read directly, since
/// everything else needs privileges.
fn partition_is_luks2_integrity(part_fd: BorrowedFd, offset: u64, size: u64) -> Result<bool> {
    const FIXED_HDR_SIZE: u64 = 0x1000;

    if size < FIXED_HDR_SIZE {
        log_debug!("Partition is too small to contain a LUKS header.");
        return Ok(false);
    }

    // Magic, version and the size of the whole header.
    let mut header = [0; 16];
    let n = pread(part_fd, &mut header, offset as libc::off_t)
        .map_err(|e| log_error_errno_field!(e, "Failed to read LUKS header."))?;
    if n != header.len() {
        log_error!("Failed to read LUKS header.");
        return Err(Errno::EIO);
    }
    if &header[..6] != b"LUKS\xba\xbe" {
        log_debug!("Partition does not have a LUKS magic header, assuming no integrity.");
        return Ok(false);
    }
    let version = u16::from_be_bytes([header[6], header[7]]);
    if version != 2 {
        log_debug!("Partition is LUKS v{version}, not LUKS2, assuming no integrity.");
        return Ok(false);
    }
    let hdr_len = header[8..]
        .first_chunk()
        .map_or(0, |b| u64::from_be_bytes(*b));
    if hdr_len > size {
        log_error!("LUKS header length exceeds partition size.");
        return Err(Errno::EINVAL);
    }
    if hdr_len <= FIXED_HDR_SIZE || offset.checked_add(hdr_len).is_none() {
        log_error!("Invalid LUKS header length: {hdr_len}.");
        return Err(Errno::EINVAL);
    }
    if hdr_len - FIXED_HDR_SIZE > 16 * 1024 * 1024 {
        log_error!("LUKS header JSON area too large: {hdr_len}.");
        return Err(Errno::EINVAL);
    }

    let mut text = vec![0; (hdr_len - FIXED_HDR_SIZE) as usize];
    let n = pread(part_fd, &mut text, (offset + FIXED_HDR_SIZE) as libc::off_t)
        .map_err(|e| log_error_errno_field!(e, "Failed to read LUKS JSON header."))?;
    if n != text.len() {
        log_error!("Failed to read LUKS JSON header.");
        return Err(Errno::EIO);
    }
    let text = text.split(|b| *b == 0).next().unwrap_or_default();
    let v = json::parse(text, json::ParseFlags::empty()).map_err(|e| {
        log_error_errno_field!(e, "Failed to parse LUKS JSON header.");
        e.errno
    })?;

    let Some(segments) = v.get("segments").and_then(|s| s.as_object()) else {
        log_debug!("LUKS JSON header lacks 'segments' information, assuming no integrity.");
        return Ok(false);
    };
    for (key, w) in segments {
        let Some(kind) = w
            .get("integrity")
            .and_then(|i| i.get("type"))
            .and_then(|t| t.as_str())
        else {
            log_debug!(
                "Failed to get integrity information from LUKS JSON for segment {key}, assuming no integrity."
            );
            return Ok(false);
        };
        if kind == "none" {
            return Ok(false);
        }
    }
    Ok(true)
}

fn image_policy_check_partition_flags(
    policy: Option<&ImagePolicy>,
    designator: P,
    gpt_flags: u64,
) -> Result {
    let policy_flags = image_policy_get_exhaustively(policy, designator);
    for (flag, name, mask, off, on) in [
        (
            SD_GPT_FLAG_READ_ONLY,
            "read-only",
            F::READ_ONLY_MASK,
            F::READ_ONLY_OFF,
            F::READ_ONLY_ON,
        ),
        (
            SD_GPT_FLAG_GROWFS,
            "growfs",
            F::GROWFS_MASK,
            F::GROWFS_OFF,
            F::GROWFS_ON,
        ),
    ] {
        let b = gpt_flags & flag != 0;
        if policy_flags & mask == if b { off } else { on } {
            log_debug!(
                "Partition {designator} has '{name}' flag incorrectly set (must be {}, is {}), refusing.",
                u8::from(!b),
                u8::from(b)
            );
            return Err(Errno::ERFKILL);
        }
    }
    Ok(())
}

/// Fills in the file system types, and with them what is known about encryption.
pub(super) fn dissected_image_probe_filesystems(
    m: &mut DissectedImage,
    fd: BorrowedFd,
    policy: Option<&ImagePolicy>,
) -> Result {
    for d in P::ALL.iter().copied() {
        let p = &mut m.partitions[d as usize];
        if !p.found {
            continue;
        }
        let (part_fd, offset, size) = match &p.mount_node_fd {
            Some(f) => (f.as_fd(), 0, u64::MAX),
            None => (fd, p.offset, p.size),
        };
        if p.fstype.is_none() {
            p.fstype = probe_filesystem_full(Some(part_fd), p.node.as_deref(), offset, size, true)?;
        }

        let found_flags = if p.fstype.as_deref() == Some("crypto_LUKS") {
            m.encrypted = true;
            let integrity = partition_is_luks2_integrity(part_fd, offset, size)?;
            F::UNUSED
                | if integrity {
                    F::ENCRYPTEDWITHINTEGRITY
                } else {
                    F::ENCRYPTED
                }
        } else {
            // Which of these it is has been checked already, from the partition table. All that is new here is that
            // it is not encrypted.
            F::UNUSED | F::UNPROTECTED | F::VERITY | F::SIGNED
        };

        if p.fstype.as_deref().is_some_and(fstype_is_ro) {
            p.rw = false;
        }
        if !p.rw {
            p.growfs = false;
        }
        image_policy_check_protection(policy, d, found_flags)?;
    }
    Ok(())
}

fn check_partition_flags(node: &str, pflags: u64, supported: u64) {
    let generic = SD_GPT_FLAG_REQUIRED_PARTITION
        | SD_GPT_FLAG_NO_BLOCK_IO_PROTOCOL
        | SD_GPT_FLAG_LEGACY_BIOS_BOOTABLE;
    let unexpected = pflags & !(supported | generic);
    for bit in (0..64).map(|i| 1u64 << i).filter(|b| unexpected & b != 0) {
        log_debug!("Unexpected partition flag {bit} set on {node}!");
    }
}

/// `raw_strip_suffixes()` of import-util.c
fn raw_strip_suffixes(name: &str) -> &str {
    const SUFFIXES: [&str; 10] = [
        ".xz",
        ".gz",
        ".bz2",
        ".zst",
        ".sysext.raw",
        ".confext.raw",
        ".raw",
        ".qcow2",
        ".img",
        ".bin",
    ];
    let mut name = name;
    while let Some(s) = SUFFIXES.iter().find_map(|s| name.strip_suffix(s)) {
        name = s;
    }
    name
}

/// `None` if that would not be a valid name.
pub fn dissected_image_name_from_path(path: &str) -> Result<Option<String>> {
    let filename = path_extract_filename(path)?;
    let name = raw_strip_suffixes(&filename);
    if !image_name_is_valid(name) {
        log_debug!("Image name {name} is not valid, ignoring.");
        return Ok(None);
    }
    Ok(Some(name.to_owned()))
}

fn dissected_image_new(path: Option<&str>) -> Result<DissectedImage> {
    let image_name = path
        .map(dissected_image_name_from_path)
        .transpose()?
        .flatten();
    Ok(DissectedImage {
        image_name,
        ..Default::default()
    })
}

/// The root hash that a signature partition is for, and the signature.
pub(super) fn acquire_sig_for_roothash(
    fd: BorrowedFd,
    partition_offset: u64,
    partition_size: u64,
) -> Result<(Vec<u8>, Vec<u8>)> {
    if partition_offset == u64::MAX || partition_size == u64::MAX {
        return Err(Errno::EINVAL);
    }
    if partition_size > 4 * 1024 * 1024 {
        log_debug!("Verity signature partition is larger than 4M, refusing.");
        return Err(Errno::EFBIG);
    }
    let mut buf = vec![0; partition_size as usize];
    if pread(fd, &mut buf, partition_offset as libc::off_t)? != buf.len() {
        return Err(Errno::EIO);
    }
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    if buf[end..].iter().any(|b| *b != 0) {
        log_debug!("Signature data contains embedded NUL byte.");
        return Err(Errno::EINVAL);
    }
    let v = json::parse(&buf[..end], json::ParseFlags::empty())
        .map_err(|e| log_debug_errno!(e.errno, "Failed to parse signature JSON data"))?;
    let field = |name: &str| {
        v.get(name).ok_or_else(|| {
            log_debug!("Signature JSON object lacks '{name}' field.");
            Errno::EINVAL
        })
    };
    let as_str = |v: &json::Value| v.as_str().map(str::to_owned).ok_or(Errno::EINVAL);

    let root_hash = as_str(field("rootHash")?)
        .and_then(sd_basic::hexdecoct::unhexmem)
        .map_err(|e| log_debug_errno!(e, "Failed to parse root hash field"))?;
    let root_hash_sig = as_str(field("signature")?)
        .and_then(sd_basic::hexdecoct::unbase64mem)
        .map_err(|e| log_debug_errno!(e, "Failed to parse signature field"))?;
    Ok((root_hash, root_hash_sig))
}

fn diskseq_should_be_used(
    whole_devname: &str,
    diskseq: u64,
    flags: DissectImageFlags,
) -> Result<bool> {
    if diskseq == 0 || !flags.contains(DissectImageFlags::DISKSEQ_DEVNODE) {
        return Ok(false);
    }
    // If this property is set, udev makes no such symlink.
    match Device::new_from_devname(whole_devname)?.property_bool("ID_IGNORE_DISKSEQ") {
        Ok(ignore) => Ok(!ignore),
        Err(Errno::ENOENT) => Ok(true),
        Err(e) => Err(e),
    }
}

/// Without `nr` it is the node of the whole device.
fn make_partition_devname(
    whole_devname: &str,
    diskseq: u64,
    nr: Option<u32>,
    flags: DissectImageFlags,
) -> Result<String> {
    let use_diskseq = diskseq_should_be_used(whole_devname, diskseq, flags).unwrap_or_else(|e| {
        log_debug_errno!(
            e,
            "Failed to determine if diskseq should be used for {whole_devname}, assuming no, ignoring"
        );
        false
    });
    match (use_diskseq, nr) {
        (false, None) => Ok(whole_devname.to_owned()),
        (false, Some(nr)) => partition_node_of(whole_devname, nr),
        (true, None) => Ok(format!("/dev/disk/by-diskseq/{diskseq}")),
        (true, Some(nr)) => Ok(format!("/dev/disk/by-diskseq/{diskseq}-part{nr}")),
    }
}

/// Opens the device, and makes sure that it belongs to the loop device. `ENXIO` if not.
fn open_partition(
    node: &str,
    is_partition: bool,
    loop_device: Option<&LoopDevice>,
) -> Result<OwnedFd> {
    let flags = OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC | OFlag::O_NOCTTY;
    let fd = open(node, flags, Mode::empty())?;
    let Some(l) = loop_device else { return Ok(fd) };

    let lookup = if is_partition {
        BlockDeviceLookupFlags::WHOLE_DISK
    } else {
        BlockDeviceLookupFlags::empty()
    };
    if block_device_new_from_fd(fd.as_fd(), lookup)?.devnum()? != l.devno {
        return Err(Errno::ENXIO);
    }
    if l.diskseq != 0 && fd_get_diskseq(fd.as_fd())? != l.diskseq {
        return Err(Errno::ENXIO);
    }
    log_debug!(
        "Opened {node} (fd={}, whole_block_devnum={}:{}, diskseq={}).",
        std::os::fd::AsRawFd::as_raw_fd(&fd),
        major(l.devno),
        minor(l.devno),
        l.diskseq
    );
    Ok(fd)
}

/// Prefers what this machine runs best.
fn compare_arch(a: Option<Architecture>, b: Option<Architecture>) -> Ordering {
    if a == b {
        return Ordering::Equal;
    }
    for preferred in [Some(native_architecture()), ARCHITECTURE_SECONDARY]
        .into_iter()
        .flatten()
    {
        if a == Some(preferred) {
            return Ordering::Greater;
        }
        if b == Some(preferred) {
            return Ordering::Less;
        }
    }
    Ordering::Equal
}

/// All that the caller asks for, as opposed to what is found.
#[derive(Clone, Copy)]
struct Request<'a> {
    verity: Option<&'a VeritySettings>,
    mount_options: Option<&'a MountOptions>,
    policy: Option<&'a ImagePolicy>,
    filter: Option<&'a ImageFilter>,
    flags: DissectImageFlags,
}

impl Request<'_> {
    fn root_hash(&self) -> Option<&[u8]> {
        self.verity
            .map(|v| v.root_hash.as_slice())
            .filter(|h| !h.is_empty())
    }

    fn mount_options(&self, d: P) -> Option<String> {
        mount_options_from_designator(self.mount_options, d).map(str::to_owned)
    }

    fn pin(&self, node: &str, is_partition: bool, m: &DissectedImage) -> Result<Option<OwnedFd>> {
        if !self
            .flags
            .contains(DissectImageFlags::PIN_PARTITION_DEVICES)
        {
            return Ok(None);
        }
        open_partition(node, is_partition, m.loop_device.as_deref()).map(Some)
    }
}

/// What a file system without partition table looks like.
struct Unpartitioned<'a> {
    devname: &'a str,
    diskseq: u64,
    uuid: Id128,
    encrypted: bool,
    mount_node_fd: Option<OwnedFd>,
    fstype: Option<String>,
    found_flags: F,
}

fn dissect_image_from_unpartitioned(
    m: &mut DissectedImage,
    rq: &Request,
    u: Unpartitioned,
) -> Result {
    if !image_filter_test(rq.filter, Some(P::Root), None) {
        return Err(Errno::ECOMM);
    }
    if !image_policy_may_use(rq.policy, P::Root)? {
        return Err(Errno::ENOPKG);
    }
    image_policy_check_protection(rq.policy, P::Root, u.found_flags)?;
    image_policy_check_partition_flags(rq.policy, P::Root, 0)?;
    let node = make_partition_devname(u.devname, u.diskseq, None, rq.flags)?;

    m.single_file_system = true;
    m.encrypted = u.encrypted;
    m.has_verity = rq.verity.is_some_and(|v| v.data_path.is_some());
    m.verity_ready = verity_settings_data_covers(rq.verity, P::Root);
    m.has_verity_sig = false;
    m.verity_sig_ready = m.verity_ready && rq.root_hash().is_some();
    m.image_uuid = u.uuid;
    m.partitions[P::Root as usize] = DissectedPartition {
        found: true,
        rw: !m.verity_ready && !u.fstype.as_deref().is_some_and(fstype_is_ro),
        partno: None,
        fstype: u.fstype,
        node: Some(node),
        mount_options: rq.mount_options(P::Root),
        mount_node_fd: u.mount_node_fd,
        size: u64::MAX,
        ..Default::default()
    };
    Ok(())
}

/// A partition that is the root if there is none that says that it is.
struct Generic {
    nr: u32,
    rw: bool,
    growfs: bool,
    uuid: Id128,
    node: String,
}

/// The partition UUIDs that belong to a root hash: its first and its last 128 bits.
#[derive(Default)]
struct ExpectedUuids {
    root: Id128,
    root_verity: Id128,
    usr: Id128,
    usr_verity: Id128,
}

impl ExpectedUuids {
    fn new(verity: Option<&VeritySettings>) -> Result<Self> {
        let Some(v) = verity.filter(|v| !v.root_hash.is_empty()) else {
            return Ok(Self::default());
        };
        let first = v
            .root_hash
            .first_chunk()
            .map(|h| Id128::from_bytes(*h))
            .ok_or(Errno::EINVAL)?;
        let last = v
            .root_hash
            .last_chunk()
            .map(|h| Id128::from_bytes(*h))
            .ok_or(Errno::EINVAL)?;
        if first.is_null() || last.is_null() {
            return Err(Errno::EINVAL);
        }
        Ok(if v.designator == Some(P::Usr) {
            Self {
                usr: first,
                usr_verity: last,
                ..Default::default()
            }
        } else {
            Self {
                root: first,
                root_verity: last,
                ..Default::default()
            }
        })
    }
}

const FLAGS_HASHES: u64 = SD_GPT_FLAG_NO_AUTO | SD_GPT_FLAG_READ_ONLY;
const FLAGS_DATA: u64 = FLAGS_HASHES | SD_GPT_FLAG_GROWFS;

/// An entry of the partition table, with its number
#[derive(Clone, Copy)]
struct Entry<'a> {
    nr: u32,
    pp: &'a Partition,
}

struct Dissection<'a> {
    fd: BorrowedFd<'a>,
    devname: &'a str,
    diskseq: u64,
    expected: ExpectedUuids,
    generic: Option<Generic>,
    multiple_generic: bool,
}

/// Fills in `m`. The errors with a meaning of their own:
/// - `ENOPKG`: neither a suitable partition table nor a file system
/// - `EADDRNOTAVAIL`: there is a root hash, but no partitions that belong to it
/// - `ENXIO`: no partition that can be root or /usr
/// - `ENOTUNIQ`: several generic partitions, any of which might be the root
/// - `ERFKILL`: the image does not match the policy
/// - `EBADR`: verity data from outside for an image with partitions
/// - `EPROTONOSUPPORT`: the kernel does not scan the device for partitions
/// - `ENOMSG`: no usable partition at all
/// - `EUCLEAN`: a file system that could be this or that
fn dissect_image(m: &mut DissectedImage, fd: BorrowedFd, devname: &str, rq: &Request) -> Result {
    let flags = rq.flags;
    let diskseq = m.loop_device.as_ref().map_or(0, |l| l.diskseq);
    let expected = ExpectedUuids::new(rq.verity)?;

    let mut b = Probe::new(fd, 0, 0)?;
    set_probe_filter(&mut b);
    b.set_sector_size(m.sector_size);
    // Without a partition table a file system is enough. A second one next to it is not.
    if !flags.contains(DissectImageFlags::GPT_ONLY) {
        b.set_superblock_flags(
            SuperblockFlags::TYPE | SuperblockFlags::USAGE | SuperblockFlags::UUID,
        );
    }
    b.enable_partitions(true);
    b.set_partition_flags(PartitionFlags::ENTRY_DETAILS);
    match b.do_safeprobe() {
        Ok(true) => {}
        Ok(false) | Err(Errno::EUCLEAN) => {
            log_debug!("Failed to identify any partition table.");
            return Err(Errno::ENOPKG);
        }
        Err(e) => return Err(e),
    }

    if !flags.contains(DissectImageFlags::GPT_ONLY)
        && flags.contains(DissectImageFlags::GENERIC_ROOT)
        || flags.contains(DissectImageFlags::NO_PARTITION_TABLE)
    {
        let from_policy = partition_policy_determine_fstype(rq.policy, P::Root);
        if matches!(b.lookup_value("USAGE"), Some(b"filesystem" | b"crypto")) {
            let (fstype, uuid) = match from_policy {
                Some((t, _)) => (Some(t.to_owned()), Id128::NULL),
                // The number of a FAT is no UUID, and too short to be good for anything.
                None => (
                    b.lookup_text("TYPE"),
                    b.lookup_id128("UUID").unwrap_or_default(),
                ),
            };
            let encrypted =
                from_policy.is_some_and(|p| p.1) || fstype.as_deref() == Some("crypto_LUKS");
            let found_flags = if verity_settings_data_covers(rq.verity, P::Root) {
                if rq.verity.is_some_and(|v| !v.root_hash_sig.is_empty()) {
                    F::SIGNED
                } else {
                    F::VERITY
                }
            } else if encrypted {
                if partition_is_luks2_integrity(fd, 0, u64::MAX)? {
                    F::ENCRYPTEDWITHINTEGRITY
                } else {
                    F::ENCRYPTED
                }
            } else {
                F::UNPROTECTED
            };
            let mount_node_fd = rq.pin(devname, false, m)?;
            let u = Unpartitioned {
                devname,
                diskseq,
                uuid,
                encrypted,
                mount_node_fd,
                fstype,
                found_flags,
            };
            return dissect_image_from_unpartitioned(m, rq, u);
        }
    }

    let is_gpt = match b.lookup_value("PTTYPE") {
        Some(b"gpt") => true,
        Some(b"dos") if !flags.contains(DissectImageFlags::GPT_ONLY) => false,
        _ => return Err(Errno::ENOPKG),
    };
    if rq.verity.is_some_and(|v| v.data_path.is_some()) {
        return Err(Errno::EBADR);
    }
    if flags.contains(DissectImageFlags::ADD_PARTITION_DEVICES)
        && !blockdev_partscan_enabled_fd(fd)?
    {
        return Err(Errno::EPROTONOSUPPORT);
    }
    if let Ok(uuid) = b.lookup_id128("PTUUID") {
        m.image_uuid = uuid;
    }
    let table = b.partitions()?.ok_or(Errno::ENOMEM)?;

    let mut d = Dissection {
        fd,
        devname,
        diskseq,
        expected,
        generic: None,
        multiple_generic: false,
    };
    for pp in &table.partitions {
        let nr = u32::try_from(pp.partno).or(Err(Errno::EIO))?;
        const MAX: u64 = i64::MAX as u64 / 512;
        for (value, what) in [
            (Some(pp.start), "Partition start LBA"),
            (Some(pp.size), "Partition size in LBA"),
            (pp.start.checked_add(pp.size), "Partition end LBA"),
        ] {
            if value.is_none_or(|v| v > MAX) {
                log_debug!("{what} too large to convert to a byte offset, refusing.");
                return Err(Errno::EOVERFLOW);
            }
        }

        // For the probing it must be a node that is certain to exist.
        let node = make_partition_devname(
            devname,
            diskseq,
            Some(nr),
            flags - DissectImageFlags::DISKSEQ_DEVNODE,
        )?;

        // It takes the kernel a moment to find all partitions. Rather than waiting for that, whoever is faster adds
        // them: EBUSY means that it was the kernel, and the device exists either way.
        if flags.contains(DissectImageFlags::ADD_PARTITION_DEVICES) {
            match block_device_add_partition(fd, pp.partno, pp.start * 512, pp.size * 512) {
                Ok(()) => log_debug!("We were quicker than kernel in adding partition {}.", nr),
                Err(Errno::EBUSY) => {
                    log_debug_errno_field!(
                        Errno::EBUSY,
                        "Kernel was quicker than us in adding partition {}.",
                        nr
                    );
                }
                Err(e) => return Err(log_debug_errno!(e, "BLKPG_ADD_PARTITION failed")),
            }
        }

        if is_gpt {
            let ignored = |what: &str, e| {
                log_debug_errno!(e, "Failed to read partition {what}, ignoring");
            };
            match (pp.uuid(), pp.type_uuid()) {
                (Err(e), _) => ignored("UUID", e),
                (_, Err(e)) => ignored("type UUID", e),
                (Ok(id), Ok(kind)) => {
                    d.gpt_partition(m, rq, Entry { nr, pp }, (kind, id), node)?;
                }
            }
        } else {
            d.mbr_partition(m, rq, Entry { nr, pp }, node)?;
        }
    }
    d.finish(m, rq)?;
    dissected_image_probe_filesystems(m, fd, rq.policy)
}

impl Dissection<'_> {
    #[expect(
        clippy::too_many_lines,
        reason = "the part of dissect_image() for GPT, with a section for each type of partition"
    )]
    fn gpt_partition(
        &mut self,
        m: &mut DissectedImage,
        rq: &Request,
        Entry { nr, pp }: Entry,
        (kind, id): (Id128, Id128),
        node: String,
    ) -> Result {
        let pflags = pp.flags;
        let label = pp.name();
        let label = label.as_deref();
        let kind = gpt_partition_type_from_uuid(kind);
        let designator = kind.designator;

        // systemd-sysupdate marks partitions that are free like this.
        if label == Some("_empty") || !image_filter_test(rq.filter, designator, label) {
            return Ok(());
        }
        log_debug!(
            "Dissecting {} partition with label {} and UUID {}.",
            designator.map_or("n/a", P::as_str),
            label.unwrap_or("n/a"),
            id.to_uuid_string()
        );

        // For the ESP it is not this flag, but the one that UEFI defines.
        if pflags & SD_GPT_FLAG_NO_AUTO != 0 && designator != Some(P::Esp) {
            log_debug!("Partition has 'no auto' flag set, ignoring.");
            return Ok(());
        }
        if rq.verity.is_none() && designator.is_some_and(partition_designator_is_verity) {
            log_debug!(
                "Partition is a verity hash or verity signature partition but no verity was requested, ignoring."
            );
            return Ok(());
        }
        if let (Some(wanted), Some(d), Some(data)) = (
            rq.verity.and_then(|v| v.designator),
            designator,
            designator.and_then(partition_verity_to_data),
        ) && data != wanted
        {
            log_debug!(
                "Partition is a {d} partition but verity was only requested for the {wanted} partition, ignoring."
            );
            return Ok(());
        }

        let mut fstype = getenv_fstype(designator);
        let (mut rw, mut growfs) = (true, false);
        let writable = pflags & SD_GPT_FLAG_READ_ONLY == 0;
        let wants_growfs = pflags & SD_GPT_FLAG_GROWFS != 0;
        let unexpected = |id: Id128, expected: Id128, d: P| {
            let mismatch = !expected.is_null() && expected != id;
            if mismatch {
                log_debug!(
                    "Partition UUID '{}' does not match expected UUID '{}' derived from {d} verity hash, ignoring.",
                    id.to_uuid_string(),
                    expected.to_uuid_string()
                );
            }
            mismatch
        };

        match designator {
            Some(d @ (P::Home | P::Srv | P::Xbootldr | P::Tmp)) => {
                check_partition_flags(&node, pflags, FLAGS_DATA);
                (rw, growfs) = (writable, wants_growfs);
                // The firmware has to read it, so that it cannot be protected. Hence not just any file system.
                if d == P::Xbootldr {
                    fstype.get_or_insert_with(|| "vfat".to_owned());
                }
            }
            Some(P::Esp) => {
                if pflags & SD_GPT_FLAG_NO_BLOCK_IO_PROTOCOL != 0 {
                    log_debug!("ESP Partition has 'no block io' flag set, ignoring.");
                    return Ok(());
                }
                fstype.get_or_insert_with(|| "vfat".to_owned());
            }
            Some(d @ (P::Root | P::Usr)) => {
                check_partition_flags(&node, pflags, FLAGS_DATA);
                if unexpected(
                    id,
                    if d == P::Root {
                        self.expected.root
                    } else {
                        self.expected.usr
                    },
                    d,
                ) {
                    return Ok(());
                }
                (rw, growfs) = (writable, wants_growfs);
            }
            Some(d @ (P::RootVerity | P::UsrVerity)) => {
                check_partition_flags(&node, pflags, FLAGS_HASHES);
                m.has_verity = true;
                let (expected, data) = if d == P::RootVerity {
                    (self.expected.root_verity, P::Root)
                } else {
                    (self.expected.usr_verity, P::Usr)
                };
                if unexpected(id, expected, data) {
                    return Ok(());
                }
                fstype = Some("DM_verity_hash".to_owned());
                rw = false;
            }
            Some(P::RootVeritySig | P::UsrVeritySig) => {
                if let Some(wanted) = rq.root_hash() {
                    let (root_hash, _) =
                        acquire_sig_for_roothash(self.fd, pp.start * 512, pp.size * 512)?;
                    if root_hash != wanted {
                        log_debug!(
                            "Verity root hash in signature JSON data ({}) doesn't match configured hash ({}).",
                            hexmem(&root_hash),
                            hexmem(wanted)
                        );
                        return Ok(());
                    }
                }
                check_partition_flags(&node, pflags, FLAGS_HASHES);
                m.has_verity_sig = true;
                fstype = Some("verity_hash_signature".to_owned());
                rw = false;
            }
            // It may be encrypted, which only probing can tell. So there is no file system type yet.
            Some(P::Swap) => check_partition_flags(&node, pflags, SD_GPT_FLAG_NO_AUTO),
            Some(P::Var) => {
                check_partition_flags(&node, pflags, FLAGS_DATA);
                // /var belongs to one installation, other than all the rest. Its UUID is derived from the machine ID, so
                // that it is not mounted in a wrong one.
                if !rq.flags.contains(DissectImageFlags::RELAX_VAR_CHECK) {
                    let var_uuid = sd_id128_get_machine_app_specific(SD_GPT_VAR)?;
                    if var_uuid != id {
                        log_debug!(
                            "Found a /var/ partition, but its UUID didn't match our expectations (found: {}, expected: {}), ignoring.",
                            id.to_uuid_string(),
                            var_uuid.to_uuid_string()
                        );
                        return Ok(());
                    }
                }
                (rw, growfs) = (writable, wants_growfs);
            }
            None if kind.uuid == SD_GPT_LINUX_GENERIC => {
                if !image_filter_test(rq.filter, Some(P::Root), label) {
                    return Ok(());
                }
                check_partition_flags(&node, pflags, FLAGS_DATA);
                self.add_generic(Generic {
                    nr,
                    rw: writable,
                    growfs: wants_growfs,
                    uuid: id,
                    node,
                });
                return Ok(());
            }
            None => return Ok(()),
        }

        let Some(d) = designator else { return Ok(()) };
        let known = &mut m.partitions[d as usize];
        if !image_policy_may_use(rq.policy, d)? {
            known.ignored |= !known.found;
            return Ok(());
        }
        if known.found {
            // The first one wins, except where the label has a version: there it is the newest.
            match compare_arch(kind.arch, known.architecture) {
                Ordering::Less => return Ok(()),
                Ordering::Equal => {
                    let newer = || {
                        strverscmp_improved(
                            label.unwrap_or_default(),
                            known.label.as_deref().unwrap_or_default(),
                        ) == Ordering::Greater
                    };
                    if !partition_designator_is_versioned(d) || !newer() {
                        return Ok(());
                    }
                }
                Ordering::Greater => {}
            }
            *known = DissectedPartition::default();
        }

        let mount_node_fd = if d == P::Swap {
            None
        } else {
            rq.pin(&node, true, m)?
        };
        m.partitions[d as usize] = DissectedPartition {
            found: true,
            partno: Some(nr),
            rw,
            growfs,
            architecture: kind.arch,
            node: Some(make_partition_devname(
                self.devname,
                self.diskseq,
                Some(nr),
                rq.flags,
            )?),
            fstype: fstype.or_else(|| {
                partition_policy_determine_fstype(rq.policy, d).map(|t| t.0.to_owned())
            }),
            label: label.map(str::to_owned),
            uuid: id,
            mount_options: rq.mount_options(d),
            mount_node_fd,
            offset: pp.start * 512,
            size: pp.size * 512,
            gpt_flags: pflags,
            ..Default::default()
        };
        Ok(())
    }

    fn mbr_partition(
        &mut self,
        m: &mut DissectedImage,
        rq: &Request,
        Entry { nr, pp }: Entry,
        node: String,
    ) -> Result {
        match pp.kind {
            // A Linux partition with the flag for being bootable.
            0x83 => {
                if pp.flags == 0x80 && image_filter_test(rq.filter, Some(P::Root), None) {
                    self.add_generic(Generic {
                        nr,
                        rw: true,
                        growfs: false,
                        uuid: Id128::NULL,
                        node,
                    });
                }
            }
            // $BOOT of the Boot Loader Specification.
            0xea => {
                if !image_filter_test(rq.filter, Some(P::Xbootldr), None) {
                    return Ok(());
                }
                let known = &mut m.partitions[P::Xbootldr as usize];
                if !image_policy_may_use(rq.policy, P::Xbootldr)? {
                    known.ignored |= !known.found;
                    return Ok(());
                }
                if known.found {
                    return Ok(());
                }
                let mount_node_fd = rq.pin(&node, true, m)?;
                m.partitions[P::Xbootldr as usize] = DissectedPartition {
                    found: true,
                    partno: Some(nr),
                    rw: true,
                    node: Some(make_partition_devname(
                        self.devname,
                        self.diskseq,
                        Some(nr),
                        rq.flags,
                    )?),
                    uuid: pp.uuid().unwrap_or_default(),
                    mount_options: rq.mount_options(P::Xbootldr),
                    mount_node_fd,
                    offset: pp.start * 512,
                    size: pp.size * 512,
                    ..Default::default()
                };
            }
            _ => {}
        }
        Ok(())
    }

    fn add_generic(&mut self, g: Generic) {
        if self.generic.is_some() {
            self.multiple_generic = true;
        } else {
            self.generic = Some(g);
        }
    }

    /// Checks whether what was found is consistent, is what was asked for, and is what the policy allows.
    #[expect(
        clippy::too_many_lines,
        reason = "the last part of dissect_image(), checks that build on each other"
    )]
    fn finish(&mut self, m: &mut DissectedImage, rq: &Request) -> Result {
        let refuse = |e: Errno, message: String| {
            log_debug!("{message}");
            Err(e)
        };

        for dd in [P::Root, P::Usr] {
            let found = |d: Option<P>| d.is_some_and(|d| m.partition(d).found);
            let (dv, ds) = (
                found(partition_verity_hash_of(dd)),
                found(partition_verity_sig_of(dd)),
            );
            if !m.partition(dd).found && (dv || ds) {
                let message = format!(
                    "Found {dd} verity hash partition without matching {dd} data partition."
                );
                return refuse(Errno::EADDRNOTAVAIL, message);
            }
            if ds && !dv {
                let message = format!(
                    "Found {dd} verity signature partition without matching {dd} verity hash partition."
                );
                return refuse(Errno::EADDRNOTAVAIL, message);
            }
        }

        let (root, usr) = (m.partition(P::Root), m.partition(P::Usr));
        if root.found
            && usr.found
            && let (Some(a), Some(b)) = (root.architecture, usr.architecture)
            && a != b
        {
            let message =
                format!("Found root and usr partitions with different architectures ({a} vs {b}).");
            return refuse(Errno::EREMOTE, message);
        }

        let want_usr =
            rq.root_hash().is_some() && rq.verity.is_some_and(|v| v.designator == Some(P::Usr));
        if !root.found
            && !usr.found
            && rq.flags.contains(DissectImageFlags::GENERIC_ROOT)
            && !want_usr
        {
            if self.multiple_generic {
                return Err(Errno::ENOTUNIQ);
            }
            if let Some(g) = self.generic.take() {
                if !image_policy_may_use(rq.policy, P::Root)? {
                    m.partitions[P::Root as usize].ignored = true;
                } else {
                    let mount_node_fd = rq.pin(&g.node, true, m)?;
                    m.partitions[P::Root as usize] = DissectedPartition {
                        found: true,
                        rw: g.rw,
                        growfs: g.growfs,
                        partno: Some(g.nr),
                        node: Some(make_partition_devname(
                            self.devname,
                            self.diskseq,
                            Some(g.nr),
                            rq.flags,
                        )?),
                        uuid: g.uuid,
                        mount_options: rq.mount_options(P::Root),
                        mount_node_fd,
                        offset: u64::MAX,
                        size: u64::MAX,
                        ..Default::default()
                    };
                }
            }
        }

        let found = |d: P| m.partition(d).found;
        if rq.flags.contains(DissectImageFlags::REQUIRE_ROOT)
            && !(found(P::Root)
                || found(P::Usr) && rq.flags.contains(DissectImageFlags::USR_NO_ROOT))
        {
            return refuse(
                Errno::ENXIO,
                "Root or usr partition requested but found neither.".into(),
            );
        }
        if found(P::RootVerity) {
            if found(P::UsrVerity) {
                let message =
                    "Found both root and usr verity enabled partitions which is not supported.";
                return refuse(Errno::ENOTUNIQ, message.into());
            }
            if found(P::Usr) {
                let message = "Found verity enabled root partition with split usr partition which is not supported.";
                return refuse(Errno::EADDRNOTAVAIL, message.into());
            }
        }

        if let Some(v) = rq.verity {
            if let Some(d) = v.designator.filter(|d| !found(*d)) {
                let message = format!(
                    "Explicit {d} verity designator was specified but did not find {d} partition."
                );
                return refuse(Errno::EADDRNOTAVAIL, message);
            }
            if !v.root_hash.is_empty() {
                let d = if v.designator == Some(P::Usr) {
                    P::Usr
                } else {
                    P::Root
                };
                if !found(d) {
                    let message = format!(
                        "Verity enabled {d} partition was requested but did not find a {d} data partition."
                    );
                    return refuse(Errno::EADDRNOTAVAIL, message);
                }
                if !partition_verity_hash_of(d).is_some_and(found) {
                    let message = format!(
                        "Verity enabled {d} partition was requested but did not find a {d} verity hash partition."
                    );
                    return refuse(Errno::EADDRNOTAVAIL, message);
                }
                m.partition_mut(d).rw = false;
                m.verity_ready = true;
                m.verity_sig_ready |= !v.root_hash_sig.is_empty();
            }
        }

        // Encryption is not known yet, so only the rest is compared with the policy.
        let mut any = false;
        for di in P::ALL.iter().copied() {
            let p = m.partition(di);
            let found_flags = if p.found {
                any = true;
                let mut f = F::ENCRYPTED | F::ENCRYPTEDWITHINTEGRITY | F::UNPROTECTED | F::UNUSED;
                if partition_verity_hash_of(di).is_some_and(|d| m.partition(d).found) {
                    f |= F::VERITY;
                    if partition_verity_sig_of(di).is_some_and(|d| m.partition(d).found) {
                        f |= F::SIGNED;
                    }
                }
                f
            } else if p.ignored {
                F::UNUSED
            } else {
                F::ABSENT
            };
            log_debug!(
                "Found for designator {di}: {}.",
                partition_policy_flags_to_string(found_flags, false)
            );
            image_policy_check_protection(rq.policy, di, found_flags)?;
            if p.found {
                image_policy_check_partition_flags(rq.policy, di, p.gpt_flags)?;
            }
        }
        if !any && !rq.flags.contains(DissectImageFlags::ALLOW_EMPTY) {
            return Err(Errno::ENOMSG);
        }
        Ok(())
    }
}

/// Uses a verity device that somebody else activated for the same root hash, without looking at `src`. `ENOPKG` if
/// that is not possible, for which the policy has to name the file system among other things.
pub fn dissected_image_new_from_existing_verity(
    src: &str,
    verity: Option<&VeritySettings>,
    options: Option<&MountOptions>,
    image_policy: Option<&ImagePolicy>,
    image_filter: Option<&ImageFilter>,
    runtime_scope: RuntimeScope,
    dissect_image_flags: DissectImageFlags,
) -> Result<DissectedImage> {
    let Some(v) = verity else {
        return Err(Errno::ENOPKG);
    };
    if runtime_scope != RuntimeScope::System
        || !dissect_image_flags.contains(DissectImageFlags::VERITY_SHARE)
        || image_policy.is_none()
        || v.data_path.is_none()
        || !matches!(v.designator, None | Some(P::Root))
        || v.root_hash.is_empty()
    {
        return Err(Errno::ENOPKG);
    }
    let (fstype, encrypted) =
        partition_policy_determine_fstype(image_policy, P::Root).ok_or(Errno::ENOPKG)?;

    let name = format!("{}-verity", hexmem(&v.root_hash));
    let node = dm_node(&name);
    let mut m = dissected_image_new(Some(src))?;
    let fd = open_partition(&node, false, None)?;
    // Upstream does not check this: the symlink may be older than the device, see activate_or_reuse().
    if dm_active_device(&name) != Ok(fstat(&fd)?.st_rdev) {
        log_debug!("{node} leads to a device that is gone, not reusing it.");
        return Err(Errno::ENXIO);
    }
    let mount_node_fd = Some(fd);
    let rq = Request {
        verity,
        mount_options: options,
        policy: image_policy,
        filter: image_filter,
        flags: dissect_image_flags,
    };
    let u = Unpartitioned {
        devname: &node,
        diskseq: 0,
        uuid: Id128::NULL,
        encrypted,
        mount_node_fd,
        fstype: Some(fstype.to_owned()),
        found_flags: if v.root_hash_sig.is_empty() {
            F::VERITY
        } else {
            F::SIGNED
        },
    };
    dissect_image_from_unpartitioned(&mut m, &rq, u)?;
    Ok(m)
}

pub fn dissect_image_file(
    path: &str,
    verity: Option<&VeritySettings>,
    mount_options: Option<&MountOptions>,
    image_policy: Option<&ImagePolicy>,
    filter: Option<&ImageFilter>,
    flags: DissectImageFlags,
) -> Result<DissectedImage> {
    let open_flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY;
    let fd = open(path, open_flags, Mode::empty())?;
    let st = fstat(&fd)?;
    stat_verify_regular(&st)?;

    let mut m = dissected_image_new(Some(path))?;
    m.image_size = st.st_size as u64;
    m.sector_size = probe_sector_size(fd.as_fd())?.0;
    dissect_image(
        &mut m,
        fd.as_fd(),
        path,
        &Request {
            verity,
            mount_options,
            policy: image_policy,
            filter,
            flags,
        },
    )?;
    Ok(m)
}

pub fn dissect_loop_device(
    loop_device: &Rc<LoopDevice>,
    verity: Option<&VeritySettings>,
    mount_options: Option<&MountOptions>,
    image_policy: Option<&ImagePolicy>,
    image_filter: Option<&ImageFilter>,
    flags: DissectImageFlags,
) -> Result<DissectedImage> {
    let mut m = dissected_image_new(Some(
        loop_device
            .backing_file
            .as_deref()
            .unwrap_or(&loop_device.node),
    ))?;
    m.loop_device = Some(loop_device.clone());
    m.image_size = loop_device.device_size;
    m.sector_size = loop_device.sector_size;
    let rq = Request {
        verity,
        mount_options,
        policy: image_policy,
        filter: image_filter,
        flags,
    };
    dissect_image(&mut m, loop_device.fd(), &loop_device.node, &rq)?;
    Ok(m)
}
