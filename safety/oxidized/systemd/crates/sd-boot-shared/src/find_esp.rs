//! `src/shared/find-esp.c`: finds the EFI system partition (ESP) and the extended boot loader partition
//! (XBOOTLDR), and checks that they are what they seem.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, fstat};
use nix::unistd::geteuid;
use sd_basic::blockdev_util::btrfs_get_block_device_at;
use sd_basic::chase::{ChaseFlags, chaseat, chaseat_prefix_root};
use sd_basic::devnum_util::format_devnum;
use sd_basic::env_util::getenv_bool;
use sd_basic::errno::errno_is_privilege;
use sd_basic::fd_util::XAT_FDROOT;
use sd_basic::id128::{Id128, sd_id128_from_string};
use sd_basic::log::{LOG_DEBUG, LOG_ERR};
use sd_basic::parse_util::{safe_atou, safe_atou64};
use sd_basic::path_util::{empty_or_root, path_is_absolute, path_is_valid};
use sd_basic::stat_util::{
    StatxRequest, fd_is_fs_type, stat_verify_directory, statx_verify_directory, xstatx_full,
};
use sd_basic::virt::{Virtualization, detect_container};
use sd_basic::{
    Errno, Result, log_debug_errno_field, log_error_errno, log_error_errno_field, log_full_errno,
    log_full_errno_field,
};
use sd_blkid::{PartitionFlags, Probe, SuperblockFlags};
use sd_device::Device;
use sd_device::devname_from_devnum;
use sd_device::{
    log_device_error_errno, log_device_error_errno_field, log_device_full, log_device_full_errno,
};
use sd_shared::{log_error_synthetic, log_full_synthetic};

const SD_GPT_ESP: Id128 = Id128::from_bytes(0xc12a7328f81f11d2ba4b00a0c93ec93bu128.to_be_bytes());
const SD_GPT_XBOOTLDR: Id128 =
    Id128::from_bytes(0xbc13c2ff59e64262a352b275fd6f7172u128.to_be_bytes());
/// The type of an XBOOTLDR partition in an MBR
const MBR_XBOOTLDR: u8 = 0xea;

/// Where a boot partition is mounted, and what is known about it.
#[derive(Debug)]
pub struct BootPartition {
    pub path: String,
    /// `O_PATH`
    pub fd: OwnedFd,
    /// The following are 0 if the checks were relaxed.
    pub part: u32,
    pub pstart: u64,
    pub psize: u64,
    pub uuid: Id128,
    pub devid: libc::dev_t,
}

/// What the partition table says.
#[derive(Default)]
struct PartitionEntry {
    part: u32,
    pstart: u64,
    psize: u64,
    uuid: Id128,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Esp,
    Xbootldr,
}

#[derive(Clone, Copy)]
struct VerifyFlags {
    kind: Kind,
    /// One of several places that are tried: it is no error if it is not there.
    searching: bool,
    /// Ask udev rather than read the partition table.
    unprivileged_mode: bool,
    skip_fstype_check: bool,
    skip_device_check: bool,
    skip_fsroot_check: bool,
}

impl VerifyFlags {
    /// `unprivileged_mode` of `None` is decided by whether we are root.
    fn init(kind: Kind, unprivileged_mode: Option<bool>, env_name_for_relaxing: &str) -> Self {
        let relaxed = getenv_bool(env_name_for_relaxing).unwrap_or_else(|e| {
            if e != Errno::ENXIO {
                log_debug_errno_field!(
                    e,
                    "Failed to parse ${env_name_for_relaxing} environment variable, assuming false."
                );
            }
            false
        });
        // Block devices are not there in containers.
        let container = detect_container().is_ok_and(|v| v != Virtualization::None);
        Self {
            kind,
            searching: false,
            unprivileged_mode: unprivileged_mode.unwrap_or_else(|| !geteuid().is_root()),
            skip_fstype_check: relaxed || kind == Kind::Xbootldr,
            skip_device_check: relaxed || container,
            skip_fsroot_check: relaxed,
        }
    }

    fn level(self) -> i32 {
        if self.searching { LOG_DEBUG } else { LOG_ERR }
    }

    /// What a place is reported as that is not the right one.
    fn errno(self, otherwise: Errno) -> Errno {
        if self.searching {
            Errno::EADDRNOTAVAIL
        } else {
            otherwise
        }
    }

    fn quiet(self, e: Errno) -> i32 {
        let expected = (self.searching && e == Errno::ENOENT)
            || (self.unprivileged_mode && errno_is_privilege(e));
        if expected { LOG_DEBUG } else { LOG_ERR }
    }
}

fn verify_esp_blkid(devid: libc::dev_t, flags: VerifyFlags) -> Result<PartitionEntry> {
    let node = devname_from_devnum(libc::S_IFBLK, devid).map_err(|e| {
        log_error_errno!(e, "Failed to get device path for {}", format_devnum(devid))
    })?;
    let refuse = |why: &str| {
        Err(log_full_synthetic!(
            flags.level(),
            flags.errno(Errno::ENODEV),
            "File system \"{node}\" {why}"
        ))
    };
    let failed = |what: &str| {
        let message = format!("Failed to probe {what} of \"{node}\"");
        move |e| log_error_errno!(e, "{message}")
    };

    let mut b = Probe::from_path(&node)
        .map_err(|e| log_error_errno!(e, "Failed to open file system \"{node}\""))?;
    b.set_superblock_flags(SuperblockFlags::TYPE);
    b.enable_partitions(true);
    b.set_partition_flags(PartitionFlags::ENTRY_DETAILS);
    let nothing = |what: &str| {
        Err(log_error_synthetic!(
            Errno::ENODEV,
            "File system \"{node}\" {what}"
        ))
    };
    match b.do_safeprobe() {
        Ok(true) => {}
        Ok(false) => return nothing("does not contain a label."),
        Err(Errno::EUCLEAN) => return nothing("is ambiguous."),
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to probe file system \"{node}\""
            ));
        }
    }

    match b.lookup_value("TYPE") {
        Some(b"vfat") => {}
        Some(_) => return refuse("is not FAT."),
        None => {
            return Err(log_full_synthetic!(
                flags.level(),
                flags.errno(Errno::ENODEV),
                "No filesystem found on \"{node}\"."
            ));
        }
    }
    match b.lookup_value("PART_ENTRY_SCHEME") {
        Some(b"gpt") => {}
        Some(_) => return refuse("is not on a GPT partition table."),
        None => return refuse("is not located on a partitioned block device."),
    }
    if b.lookup_id128("PART_ENTRY_TYPE") != Ok(SD_GPT_ESP) {
        return refuse("has wrong type for an EFI System Partition (ESP).");
    }
    Ok(PartitionEntry {
        uuid: b
            .lookup_id128("PART_ENTRY_UUID")
            .map_err(failed("partition entry UUID"))?,
        part: safe_atou(&b.lookup_text("PART_ENTRY_NUMBER").unwrap_or_default()).map_err(|e| {
            log_full_errno_field!(LOG_ERR, e, "Failed to parse PART_ENTRY_NUMBER field.")
        })?,
        pstart: b
            .lookup_u64("PART_ENTRY_OFFSET")
            .map_err(failed("partition offset"))?,
        psize: b
            .lookup_u64("PART_ENTRY_SIZE")
            .map_err(failed("partition size"))?,
    })
}

fn verify_esp_udev(devid: libc::dev_t, flags: VerifyFlags) -> Result<PartitionEntry> {
    let d = Device::new_from_devnum('b', devid)
        .map_err(|e| log_error_errno!(e, "Failed to get device from device number"))?;
    let node = d
        .devname()
        .map_err(|e| log_device_error_errno!(&d, e, "Failed to get device node"))?;
    let property = |name: &str| {
        d.property_value(name)
            .map_err(|e| log_device_error_errno!(&d, e, "Failed to get device property"))
    };
    let refuse = |why: &str| {
        log_device_full!(&d, flags.level(), "File system \"{node}\" {why}");
        Err(flags.errno(Errno::ENODEV))
    };

    if property("ID_FS_TYPE")? != "vfat" {
        return refuse("is not FAT.");
    }
    match d.property_value("ID_PART_ENTRY_SCHEME") {
        Ok(v) if v == "gpt" => {}
        Ok(_) => return refuse("is not on a GPT partition table."),
        Err(e) => {
            let (level, e) = if e == Errno::ENOENT {
                (flags.level(), flags.errno(e))
            } else {
                (LOG_ERR, e)
            };
            return Err(log_device_full_errno!(
                &d,
                level,
                e,
                "Failed to get device property"
            ));
        }
    }
    if sd_id128_from_string(&property("ID_PART_ENTRY_TYPE")?) != Ok(SD_GPT_ESP) {
        return refuse("has wrong type for an EFI System Partition (ESP).");
    }

    let uuid = property("ID_PART_ENTRY_UUID")?;
    let number = |name: &str| {
        safe_atou64(&property(&format!("ID_{name}"))?)
            .map_err(|e| log_device_error_errno_field!(&d, e, "Failed to parse {name} field."))
    };

    Ok(PartitionEntry {
        uuid: sd_id128_from_string(&uuid).inspect_err(|e| {
            log_device_error_errno_field!(
                &d,
                e,
                "Partition \"{node}\" has invalid UUID \"{uuid}\"."
            );
        })?,
        part: safe_atou(&property("ID_PART_ENTRY_NUMBER")?).inspect_err(|e| {
            log_device_error_errno_field!(&d, e, "Failed to parse PART_ENTRY_NUMBER field.");
        })?,
        pstart: number("PART_ENTRY_OFFSET")?,
        psize: number("PART_ENTRY_SIZE")?,
    })
}

fn verify_xbootldr_blkid(devid: libc::dev_t, flags: VerifyFlags) -> Result<PartitionEntry> {
    let node = devname_from_devnum(libc::S_IFBLK, devid).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to get block device path for {}",
            format_devnum(devid)
        )
    })?;
    let failed = |what: &str| {
        let message = format!("{node}: Failed to probe {what}");
        move |e| log_error_errno!(e, "{message}")
    };
    let mut b = Probe::from_path(&node)
        .map_err(|e| log_error_errno!(e, "{node}: Failed to create blkid probe"))?;
    b.enable_partitions(true);
    b.set_partition_flags(PartitionFlags::ENTRY_DETAILS);
    let nothing = |what: &str| {
        Err(log_error_synthetic!(
            Errno::ENODEV,
            "{node}: File system {what}"
        ))
    };
    match b.do_safeprobe() {
        Ok(true) => {}
        Ok(false) => return nothing("does not contain a label."),
        Err(Errno::EUCLEAN) => return nothing("is ambiguous."),
        Err(e) => return Err(failed("file system")(e)),
    }

    let wrong = |otherwise: Errno, what: String| {
        Err(log_full_synthetic!(
            flags.level(),
            flags.errno(otherwise),
            "{node}: {what}"
        ))
    };
    let Some(scheme) = b.lookup_text("PART_ENTRY_SCHEME") else {
        return wrong(Errno::EIO, "Failed to probe PART_ENTRY_SCHEME.".to_owned());
    };
    let kind = b.lookup_text("PART_ENTRY_TYPE").unwrap_or_default();
    match scheme.as_str() {
        "gpt" if b.lookup_id128("PART_ENTRY_TYPE") != Ok(SD_GPT_XBOOTLDR) => wrong(
            Errno::ENODEV,
            format!("Partition has wrong PART_ENTRY_TYPE={kind} for XBOOTLDR partition."),
        ),
        "gpt" => Ok(PartitionEntry {
            uuid: b
                .lookup_id128("PART_ENTRY_UUID")
                .map_err(failed("PART_ENTRY_UUID"))?,
            ..Default::default()
        }),
        "dos" if kind != "0xea" => wrong(
            Errno::ENODEV,
            format!("Wrong PART_ENTRY_TYPE={kind} for XBOOTLDR partition."),
        ),
        "dos" => Ok(PartitionEntry::default()),
        _ => wrong(
            Errno::ENODEV,
            format!("Not on a GPT or DOS partition table (PART_ENTRY_SCHEME={scheme})."),
        ),
    }
}

fn verify_xbootldr_udev(devid: libc::dev_t, flags: VerifyFlags) -> Result<PartitionEntry> {
    let d = Device::new_from_devnum('b', devid).map_err(|e| {
        log_error_errno!(e, "Failed to get block device for {}", format_devnum(devid))
    })?;
    let property = |name: &str| {
        d.property_value(name)
            .map_err(|e| log_device_error_errno!(&d, e, "Failed to query {name}"))
    };
    let refuse = |why: String| {
        log_device_full!(&d, flags.level(), "{why}");
        Err(flags.errno(Errno::ENODEV))
    };

    let scheme = d.property_value("ID_PART_ENTRY_SCHEME").map_err(|e| {
        let (level, e) = if e == Errno::ENOENT {
            (flags.level(), flags.errno(e))
        } else {
            (LOG_ERR, e)
        };
        log_device_full_errno!(&d, level, e, "Failed to query ID_PART_ENTRY_SCHEME")
    })?;
    match scheme.as_str() {
        "gpt" => {
            let v = property("ID_PART_ENTRY_TYPE")?;
            let kind = sd_id128_from_string(&v).map_err(|e| {
                log_device_error_errno!(&d, e, "Failed to parse ID_PART_ENTRY_TYPE={v}")
            })?;
            if kind != SD_GPT_XBOOTLDR {
                return refuse(format!(
                    "Partition has wrong ID_PART_ENTRY_TYPE={v} for XBOOTLDR partition."
                ));
            }
            let v = property("ID_PART_ENTRY_UUID")?;
            let uuid = sd_id128_from_string(&v).map_err(|e| {
                log_device_error_errno!(&d, e, "Partition has invalid UUID ID_PART_ENTRY_TYPE={v}")
            })?;
            Ok(PartitionEntry {
                uuid,
                ..Default::default()
            })
        }
        "dos" => match property("ID_PART_ENTRY_TYPE")? {
            v if v == format!("0x{MBR_XBOOTLDR:x}") => Ok(PartitionEntry::default()),
            v => refuse(format!(
                "Wrong ID_PART_ENTRY_TYPE={v} for XBOOTLDR partition."
            )),
        },
        _ => refuse(format!(
            "Not on a GPT or DOS partition table (ID_PART_ENTRY_SCHEME={scheme})."
        )),
    }
}

/// Checks that a file system is mounted at this directory. Returns its device, `None` if that is none or not a single
/// one.
fn verify_fsroot_dir(
    path: &str,
    fd: BorrowedFd<'_>,
    flags: VerifyFlags,
) -> Result<Option<libc::dev_t>> {
    let request = StatxRequest {
        mandatory_mask: libc::STATX_TYPE | libc::STATX_INO,
        mandatory_attributes: libc::STATX_ATTR_MOUNT_ROOT as u64,
        ..Default::default()
    };
    let (sx, _) = xstatx_full(fd, "", 0, request).map_err(|e| {
        log_full_errno!(
            flags.quiet(e),
            e,
            "Failed to determine block device node of \"{path}\""
        )
    })?;
    statx_verify_directory(&sx).inspect_err(|e| {
        log_error_errno_field!(e, "Path \"{path}\" is not a directory");
    })?;
    if sx.stx_attributes & libc::STATX_ATTR_MOUNT_ROOT as u64 == 0 {
        return Err(log_full_synthetic!(
            flags.level(),
            flags.errno(Errno::ENODEV),
            "Directory \"{path}\" is not the root of the file system."
        ));
    }
    if flags.skip_device_check {
        return Ok(None);
    }
    if sx.stx_dev_major == 0 {
        return btrfs_get_block_device_at(fd, "");
    }
    Ok(Some(libc::makedev(sx.stx_dev_major, sx.stx_dev_minor)))
}

fn verify_partition(rfd: BorrowedFd<'_>, path: &str, flags: VerifyFlags) -> Result<BootPartition> {
    let failed = |e| log_full_errno!(flags.quiet(e), e, "Failed to open directory \"{path}\"");
    let chased = chaseat(rfd, rfd, path, ChaseFlags::TRIGGER_AUTOFS).map_err(failed)?;
    let p = chased.path;
    let fd = chased.fd.ok_or(Errno::EBADF)?;

    if !flags.skip_fstype_check {
        let is_fat = fd_is_fs_type(fd.as_fd(), libc::MSDOS_SUPER_MAGIC as _).map_err(|e| {
            let level = if flags.unprivileged_mode && e == Errno::EACCES {
                LOG_DEBUG
            } else {
                LOG_ERR
            };
            log_full_errno!(level, e, "Failed to check file system type of \"{p}\"")
        })?;
        if !is_fat {
            return Err(log_full_synthetic!(
                flags.level(),
                flags.errno(Errno::ENODEV),
                "File system \"{p}\" is not a FAT EFI System Partition (ESP) file system."
            ));
        }
    }

    let mut devid = None;
    if !flags.skip_fsroot_check {
        devid = verify_fsroot_dir(&p, fd.as_fd(), flags)?;
    }
    let entry = if flags.skip_device_check {
        PartitionEntry::default()
    } else {
        let Some(devid) = devid else {
            let hint = if flags.kind == Kind::Xbootldr && !flags.searching {
                "\nHint: set $SYSTEMD_RELAX_XBOOTLDR_CHECKS=yes environment variable to bypass this and further \
                 verifications for the directory."
            } else {
                ""
            };
            return Err(log_full_synthetic!(
                flags.level(),
                flags.errno(Errno::ENODEV),
                "Could not determine backing block device of directory \"{p}\" (btrfs RAID?).{hint}"
            ));
        };
        match (flags.kind, flags.unprivileged_mode) {
            (Kind::Esp, true) => verify_esp_udev(devid, flags)?,
            (Kind::Esp, false) => verify_esp_blkid(devid, flags)?,
            (Kind::Xbootldr, true) => verify_xbootldr_udev(devid, flags)?,
            (Kind::Xbootldr, false) => verify_xbootldr_blkid(devid, flags)?,
        }
    };
    Ok(BootPartition {
        path: p,
        fd,
        part: entry.part,
        pstart: entry.pstart,
        psize: entry.psize,
        uuid: entry.uuid,
        devid: devid.unwrap_or(0),
    })
}

/// A path from the environment is taken as it is.
fn partition_from_environment(
    rfd: BorrowedFd<'_>,
    name: &str,
    what: &str,
) -> Result<Option<BootPartition>> {
    let Ok(path) = std::env::var(name) else {
        return Ok(None);
    };
    if !path_is_valid(&path) || !path_is_absolute(&path) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "${name} does not refer to an absolute path, refusing to use it: \"{path}\""
        ));
    }
    let chased = chaseat(rfd, rfd, &path, ChaseFlags::TRIGGER_AUTOFS)
        .map_err(|e| log_error_errno!(e, "Failed to resolve path \"{path}\""))?;
    let (p, fd) = (chased.path, chased.fd.ok_or(Errno::EBADF)?);
    let st = fstat(&fd).map_err(|e| log_error_errno!(e, "Failed to stat '{p}'"))?;
    stat_verify_directory(&st)
        .map_err(|e| log_error_errno_field!(e, "{what} path '{p}' is not a directory."))?;
    Ok(Some(BootPartition {
        path: p,
        fd,
        part: 0,
        pstart: 0,
        psize: 0,
        uuid: Id128::NULL,
        devid: st.st_dev,
    }))
}

fn find_partition_at(
    rfd: BorrowedFd<'_>,
    path: Option<&str>,
    env_name: &str,
    places: &[&str],
    flags: VerifyFlags,
) -> Result<BootPartition> {
    // One that was asked for explicitly is checked, and errors are errors.
    if let Some(path) = path {
        return verify_partition(rfd, path, flags);
    }
    let what = if flags.kind == Kind::Esp {
        "ESP"
    } else {
        "XBOOTLDR"
    };
    if let Some(p) = partition_from_environment(rfd, env_name, what)? {
        return Ok(p);
    }
    for dir in places {
        match verify_partition(
            rfd,
            dir,
            VerifyFlags {
                searching: true,
                ..flags
            },
        ) {
            Err(Errno::ENOENT | Errno::EADDRNOTAVAIL | Errno::ENOTDIR | Errno::ENOTTY) => {}
            r => return r,
        }
    }
    Err(Errno::ENOKEY)
}

/// Finds and checks the ESP, `path` if that is given. `ENOKEY` if there is none, which is the only error that is not
/// logged. With `unprivileged_mode` missing permissions are not logged loudly. The path is below `rfd`.
pub fn find_esp_and_warn_at(
    rfd: BorrowedFd<'_>,
    path: Option<&str>,
    unprivileged_mode: Option<bool>,
) -> Result<BootPartition> {
    let flags = VerifyFlags::init(Kind::Esp, unprivileged_mode, "SYSTEMD_RELAX_ESP_CHECKS");
    find_partition_at(
        rfd,
        path,
        "SYSTEMD_ESP_PATH",
        &["/efi", "/boot", "/boot/efi"],
        flags,
    )
}

/// As [`find_esp_and_warn_at`], for the XBOOTLDR partition. There only are UUID and device.
pub fn find_xbootldr_and_warn_at(
    rfd: BorrowedFd<'_>,
    path: Option<&str>,
    unprivileged_mode: Option<bool>,
) -> Result<BootPartition> {
    let flags = VerifyFlags::init(
        Kind::Xbootldr,
        unprivileged_mode,
        "SYSTEMD_RELAX_XBOOTLDR_CHECKS",
    );
    find_partition_at(rfd, path, "SYSTEMD_XBOOTLDR_PATH", &["/boot"], flags)
}

fn below_root(
    root: Option<&str>,
    find: impl FnOnce(BorrowedFd<'_>) -> Result<BootPartition>,
) -> Result<BootPartition> {
    let opened = match root {
        Some(root) if !empty_or_root(Some(root)) => Some(open(
            root,
            OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?),
        _ => None,
    };
    let mut p = find(opened.as_ref().map_or(XAT_FDROOT, AsFd::as_fd))?;
    p.path = chaseat_prefix_root(&p.path, root)?;
    Ok(p)
}

/// As [`find_esp_and_warn_at`], but the path that is returned includes the root.
pub fn find_esp_and_warn(
    root: Option<&str>,
    path: Option<&str>,
    unprivileged_mode: Option<bool>,
) -> Result<BootPartition> {
    below_root(root, |rfd| {
        find_esp_and_warn_at(rfd, path, unprivileged_mode)
    })
}

/// As [`find_xbootldr_and_warn_at`], but the path that is returned includes the root.
pub fn find_xbootldr_and_warn(
    root: Option<&str>,
    path: Option<&str>,
    unprivileged_mode: Option<bool>,
) -> Result<BootPartition> {
    below_root(root, |rfd| {
        find_xbootldr_and_warn_at(rfd, path, unprivileged_mode)
    })
}
