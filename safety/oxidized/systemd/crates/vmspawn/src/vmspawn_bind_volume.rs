//! `src/vmspawn/vmspawn-bind-volume.c`: volumes of storage providers as disks of the machine.

use std::os::fd::{AsFd, OwnedFd};

use nix::fcntl::OFlag;
use nix::sys::stat::{FileStat, SFlag, fstat};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::stat_util::stat_verify_regular_or_block;
use sd_basic::{Errno, Result, log_debug, log_error_errno};
use sd_daemon_shared::varlink_event::VarlinkLink;
use sd_machine_shared::machine_util::{BindVolume, DiskType};
use sd_machine_shared::storage_util::{StorageError, VolumeType, storage_acquire_volume};

use crate::vmspawn::VirtualMachine;
use crate::vmspawn_qmp::{DriveInfo, QmpDriveFlags, vmspawn_qmp_add_block_device};

/// `None` if there is no such type.
pub fn disk_type_from_bind_volume_config(config: Option<&str>) -> Option<DiskType> {
    match config.filter(|c| !c.is_empty()) {
        None => Some(DiskType::VirtioBlk),
        Some(config) => DiskType::from_string(config),
    }
}

pub fn is_block_device(st: &FileStat) -> bool {
    st.st_mode & SFlag::S_IFMT.bits() == SFlag::S_IFBLK.bits()
}

/// How a descriptor was opened. `EBADF` if nothing can be read from it.
pub fn open_mode(fd: &OwnedFd) -> Result<OFlag> {
    let oflags = nix::fcntl::fcntl(fd, nix::fcntl::F_GETFL)?;
    let oflags = OFlag::from_bits_retain(oflags);
    let mode = oflags & OFlag::O_ACCMODE;
    if oflags.contains(OFlag::O_PATH) || mode == OFlag::O_WRONLY {
        return Err(Errno::EBADF);
    }
    Ok(mode)
}

fn vmspawn_bind_volume_acquire(
    scope: RuntimeScope,
    v: &BindVolume,
) -> std::result::Result<DriveInfo, StorageError> {
    let local = |e: Errno| (e, None);
    let dt = disk_type_from_bind_volume_config(v.config.as_deref())
        .ok_or(Errno::EINVAL)
        .map_err(local)?;
    let reply = storage_acquire_volume(scope, v, false)?;
    if reply.type_ == VolumeType::Dir {
        log_debug!("Directory volumes are not supported for vmspawn block devices.");
        return Err(local(Errno::EOPNOTSUPP));
    }
    let st = fstat(&reply.fd).map_err(local)?;
    stat_verify_regular_or_block(&st).map_err(local)?;

    let mut d = DriveInfo::new(&v.volume, "raw", dt, reply.fd);
    d.id = Some(format!("{}:{}", v.provider, v.volume));
    d.flags.set(
        QmpDriveFlags::BLOCK_DEVICE,
        reply.type_ == VolumeType::Blk || is_block_device(&st),
    );
    d.flags.set(
        QmpDriveFlags::READ_ONLY,
        reply.read_only == Some(true) || dt == DiskType::VirtioScsiCdrom,
    );
    Ok(d)
}

/// Attaches what a client has passed to the running machine, and replies to it later.
pub fn vmspawn_bind_volume_attach_fd(
    m: &mut VirtualMachine,
    link: &VarlinkLink<VirtualMachine>,
    fd: OwnedFd,
    name: &str,
    config: Option<&str>,
) -> Result {
    let dt = disk_type_from_bind_volume_config(config).ok_or(Errno::EINVAL)?;
    let st = fstat(fd.as_fd())?;
    stat_verify_regular_or_block(&st)?;
    let mode = open_mode(&fd)?;

    let mut d = DriveInfo::new(name, "raw", dt, fd);
    d.id = Some(name.to_owned());
    d.flags
        .set(QmpDriveFlags::BLOCK_DEVICE, is_block_device(&st));
    d.flags.set(
        QmpDriveFlags::READ_ONLY,
        dt == DiskType::VirtioScsiCdrom || mode == OFlag::O_RDONLY,
    );
    d.flags |= QmpDriveFlags::REMOVABLE;
    d.link = Some(link.clone());
    vmspawn_qmp_add_block_device(m, d)
}

/// `--bind-volume=`
pub fn vmspawn_bind_volume_prepare_boot(
    scope: RuntimeScope,
    volumes: &[BindVolume],
    drives: &mut Vec<DriveInfo>,
) -> Result {
    for v in volumes {
        let d = vmspawn_bind_volume_acquire(scope, v).map_err(|(e, error_id)| {
            let error_id = error_id.map(|id| format!(" ({id})")).unwrap_or_default();
            log_error_errno!(
                e,
                "Failed to acquire storage volume '{}:{}'{error_id}",
                v.provider,
                v.volume
            )
        })?;
        drives.push(d);
    }
    Ok(())
}
