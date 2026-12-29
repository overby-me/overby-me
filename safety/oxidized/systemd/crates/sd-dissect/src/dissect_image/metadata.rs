//! The part of dissect-image.c that looks into an image: what it says about itself in /etc/os-release and so on.

use std::io::{Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use nix::fcntl::OFlag;
use nix::unistd::pipe2;
use sd_basic::architecture::Architecture;
use sd_basic::chase::{ChaseFlags, chase, chase_and_open};
use sd_basic::copy::{CopyFlags, copy_bytes};
use sd_basic::env_file::load_env_data_pairs;
use sd_basic::errno::errno_of;
use sd_basic::gpt::PartitionDesignator;
use sd_basic::hostname_setup::read_etc_hostname_stream;
use sd_basic::id128::{Id128, sd_id128_from_string};
use sd_basic::namespace_util::{detach_mount_namespace_harder, detach_mount_namespace_userns};
use sd_basic::os_util::{Extension, ImageClass, open_extension_release};
use sd_basic::pidref::KillOnDrop;
use sd_basic::process_util::{
    ForkFlags, ForkResult, WaitFlags, pidref_safe_fork, pidref_wait_for_terminate_and_check,
    read_errno, report_errno_and_exit,
};
use sd_basic::user_util::UID_INVALID;
use sd_basic::{Errno, Result};

use super::{
    DissectImageFlags, DissectedImage, dissected_image_mount, get_common_dissect_directory,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Meta {
    Hostname,
    MachineId,
    MachineInfo,
    OsRelease,
    InitrdRelease,
    SysextRelease,
    ConfextRelease,
    HasInitSystem,
}

const METAS: [(Meta, &str, &[&str]); 8] = [
    (Meta::Hostname, "/etc/hostname", &["/etc/hostname"]),
    (Meta::MachineId, "/etc/machine-id", &["/etc/machine-id"]),
    (
        Meta::MachineInfo,
        "/etc/machine-info",
        &["/etc/machine-info"],
    ),
    (
        Meta::OsRelease,
        "/etc/os-release",
        &["/etc/os-release", "/usr/lib/os-release"],
    ),
    (
        Meta::InitrdRelease,
        "/etc/initrd-release",
        &["/etc/initrd-release", "/usr/lib/initrd-release"],
    ),
    (Meta::SysextRelease, "sysext-release", &[]),
    (Meta::ConfextRelease, "confext-release", &[]),
    (Meta::HasInitSystem, "has-init-system", &[]),
];

/// In the child: `None` if there is nothing to tell.
fn open_meta(
    meta: Meta,
    paths: &[&str],
    image_name: Option<&str>,
    root: &str,
) -> Result<Option<OwnedFd>> {
    let image_class = match meta {
        Meta::SysextRelease => ImageClass::Sysext,
        Meta::ConfextRelease => ImageClass::Confext,
        _ => {
            let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOCTTY;
            let mut e = Errno::ENOENT;
            for p in paths {
                match chase_and_open(p, Some(root), ChaseFlags::PREFIX_ROOT, flags) {
                    Ok(fd) => return Ok(Some(fd)),
                    Err(x) => e = x,
                }
            }
            return Err(e);
        }
    };
    // Not a fixed path: the file has the name of the image, or that which it had before it was deployed.
    let Some(name) = image_name else {
        return Ok(None);
    };
    let extension = Extension {
        image_class,
        name,
        relax_extension_release_check: false,
    };
    open_extension_release(Some(root), Some(extension)).map(|(_, fd)| Some(fd))
}

fn has_init_system(root: &str) -> bool {
    // systemd with a merged /usr/ and without, and what the kernel looks for.
    [
        "/usr/lib/systemd/systemd",
        "/lib/systemd/systemd",
        "/sbin/init",
    ]
    .iter()
    .any(
        |init| match chase(init, Some(root), ChaseFlags::PREFIX_ROOT) {
            Ok(_) => true,
            Err(e) => {
                if e != Errno::ENOENT {
                    log_debug_errno!(e, "Failed to resolve {init}, ignoring");
                }
                false
            }
        },
    )
}

/// Mounts the image where nobody else sees it, and writes what is asked for into the pipes.
fn child(
    m: &mut DissectedImage,
    root: &str,
    userns_fd: Option<BorrowedFd>,
    extra_flags: DissectImageFlags,
    pipes: Vec<(std::io::PipeReader, std::io::PipeWriter)>,
) -> Result {
    match userns_fd {
        None => detach_mount_namespace_harder(0, 0),
        Some(fd) => detach_mount_namespace_userns(fd),
    }
    .map_err(|e| log_debug_errno!(e, "Failed to detach mount namespace"))?;
    let flags = extra_flags
        | DissectImageFlags::READ_ONLY
        | DissectImageFlags::MOUNT_ROOT_ONLY
        | DissectImageFlags::USR_NO_ROOT;
    dissected_image_mount(m, Some(root), UID_INVALID, UID_INVALID, None, flags)
        .map_err(|e| log_debug_errno!(e, "Failed to mount dissected image"))?;

    let (readers, writers): (Vec<_>, Vec<_>) = pipes.into_iter().unzip();
    drop(readers);
    for ((meta, label, paths), mut w) in METAS.into_iter().zip(writers) {
        if meta == Meta::HasInitSystem {
            w.write_all(&[has_init_system(root).into()])
                .map_err(|e| errno_of(&e))?;
            continue;
        }
        match open_meta(meta, paths, m.image_name.as_deref(), root) {
            Ok(None) => {}
            Ok(Some(fd)) => {
                copy_bytes(fd.as_fd(), w.as_fd(), u64::MAX, CopyFlags::empty())?;
            }
            Err(e) => {
                log_debug_errno!(e, "Failed to read {label} file of image, ignoring");
            }
        }
    }
    Ok(())
}

fn parse_machine_id(data: &[u8]) -> Id128 {
    let line = data.split(|b| *b == b'\n').next().unwrap_or_default();
    let line = String::from_utf8_lossy(line);
    match (line.len(), data.len()) {
        (_, 0) => log_debug!("/etc/machine-id file of image is empty."),
        (32, 33..) => match sd_id128_from_string(&line) {
            Ok(id) => return id,
            Err(e) => {
                log_debug_errno_field!(e, "Image contains invalid /etc/machine-id: {line}");
            }
        },
        _ if line == "uninitialized" => {
            log_debug!(
                "/etc/machine-id file of image is uninitialized (likely aborted first boot)."
            );
        }
        (n, _) => log_debug!("/etc/machine-id file of image has unexpected length {n}."),
    }
    Id128::NULL
}

/// Reads hostname, machine ID, os-release and the like, for which the image is mounted for a moment. If a file is
/// missing or not valid that is only logged.
pub fn dissected_image_acquire_metadata(
    m: &mut DissectedImage,
    userns_fd: Option<BorrowedFd>,
    extra_flags: DissectImageFlags,
) -> Result {
    let pipes = METAS
        .iter()
        .map(|_| std::io::pipe().map_err(|e| errno_of(&e)))
        .collect::<Result<Vec<_>>>()?;
    let root = get_common_dissect_directory()?;
    let (error_read, error_write) = pipe2(OFlag::O_CLOEXEC)?;

    let pidref = match pidref_safe_fork(
        "(sd-dissect)",
        ForkFlags::RESET_SIGNALS | ForkFlags::DEATHSIG_SIGTERM,
    )? {
        ForkResult::Child(_) => {
            drop(error_read);
            report_errno_and_exit(
                error_write.as_fd(),
                child(m, &root, userns_fd, extra_flags, pipes),
            )
        }
        ForkResult::Parent(p) => p,
    };
    let mut child = KillOnDrop {
        pidref,
        signal: libc::SIGKILL,
    };
    drop(error_write);

    let (readers, writers): (Vec<_>, Vec<_>) = pipes.into_iter().unzip();
    drop(writers);
    let (mut hostname, mut machine_id, mut init) = (None, Id128::NULL, None);
    let mut lists: [Vec<String>; 5] = Default::default();
    for ((meta, _, _), mut r) in METAS.into_iter().zip(readers) {
        let mut data = Vec::new();
        if let Err(e) = r.read_to_end(&mut data) {
            log_debug_errno!(errno_of(&e), "Failed to read from pipe, ignoring");
        }
        let (i, fname, what) = match meta {
            Meta::Hostname => {
                hostname = read_etc_hostname_stream(&mut data.as_slice(), false)
                    .map_err(|e| log_debug_errno!(e, "Failed to read /etc/hostname of image"))
                    .ok();
                continue;
            }
            Meta::MachineId => {
                machine_id = parse_machine_id(&data);
                continue;
            }
            Meta::HasInitSystem => {
                init = data.first().map(|b| *b != 0);
                if init.is_none() {
                    log_debug_errno!(Errno::EIO, "Failed to read has-init-system boolean");
                }
                continue;
            }
            Meta::MachineInfo => (0, "machine-info", "/etc/machine-info"),
            Meta::OsRelease => (1, "os-release", "OS release file"),
            Meta::InitrdRelease => (2, "initrd-release", "initrd release file"),
            Meta::SysextRelease => (3, "sysext-release", "sysext release file"),
            Meta::ConfextRelease => (4, "confext-release", "confext release file"),
        };
        match load_env_data_pairs(&data, fname) {
            Ok(l) => lists[i] = l,
            Err(e) => {
                log_debug_errno!(e, "Failed to read {what} of image");
            }
        }
    }

    let status = pidref_wait_for_terminate_and_check(
        Some("(sd-dissect)"),
        &child.pidref,
        WaitFlags::empty(),
    )?;
    // It is gone, and there is nothing to kill any more.
    child.pidref.take();
    read_errno(error_read.as_fd())?;
    if status != libc::EXIT_SUCCESS {
        return Err(Errno::EPROTO);
    }

    m.hostname = hostname;
    m.machine_id = machine_id;
    m.has_init_system = init;
    [
        m.machine_info,
        m.os_release,
        m.initrd_release,
        m.sysext_release,
        m.confext_release,
    ] = lists;
    Ok(())
}

/// The architecture that the image says it is for, by the type of its partitions.
pub fn dissected_image_architecture(m: &DissectedImage) -> Option<Architecture> {
    [PartitionDesignator::Root, PartitionDesignator::Usr]
        .iter()
        .find_map(|d| {
            let p = m.partition(*d);
            p.architecture.filter(|_| p.found)
        })
}

pub fn dissected_image_is_bootable_os(m: Option<&DissectedImage>) -> bool {
    m.is_some_and(|m| m.has_init_system == Some(true))
}

pub fn dissected_image_is_bootable_uefi(m: Option<&DissectedImage>) -> bool {
    m.is_some_and(|m| m.partition(PartitionDesignator::Esp).found)
        && dissected_image_is_bootable_os(m)
}

pub fn dissected_image_is_portable(m: &DissectedImage) -> bool {
    m.os_release
        .as_chunks::<2>()
        .0
        .iter()
        .any(|p| matches!(p[0].as_str(), "PORTABLE_PREFIXES" | "PORTABLE_SCOPE"))
}

pub fn dissected_image_is_initrd(m: &DissectedImage) -> bool {
    !m.initrd_release.is_empty()
}
