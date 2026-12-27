//! `src/clonesetup/clonesetup-ioctl.c`

use std::os::fd::AsRawFd;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use sd_basic::log::LOG_ERR;
use sd_basic::{Errno, Result, log_debug_errno, log_error_errno, log_full_errno_field, log_info};
use sd_device::Device;
use sd_shared::log_error_synthetic;

const fn dm_request(nr: libc::Ioctl) -> libc::Ioctl {
    0xC138_FD00 | nr
}
const DM_DEV_CREATE: libc::Ioctl = dm_request(3);
const DM_DEV_REMOVE: libc::Ioctl = dm_request(4);
const DM_DEV_SUSPEND: libc::Ioctl = dm_request(6);
const DM_TABLE_LOAD: libc::Ioctl = dm_request(9);
const DM_TARGET_MSG: libc::Ioctl = dm_request(14);

/// The version we ask for. This is the one that brought deferred removal, newer ones are compatible.
const DM_VERSION: [u32; 3] = [4, 27, 0];

const DM_DEFERRED_REMOVE: u32 = 1 << 17;

const SECTOR_SIZE: u64 = 512;

#[repr(C)]
#[derive(Clone, Copy)]
struct DmIoctl {
    version: [u32; 3],
    data_size: u32,
    data_start: u32,
    target_count: u32,
    open_count: i32,
    flags: u32,
    event_nr: u32,
    padding: u32,
    dev: u64,
    name: [u8; 128],
    uuid: [u8; 129],
    data: [u8; 7],
}

const HEADER: usize = size_of::<DmIoctl>();
const _: () = assert!(HEADER == 312, "the size of struct dm_ioctl");

impl DmIoctl {
    fn new() -> Self {
        Self {
            version: DM_VERSION,
            data_size: 0,
            data_start: 0,
            target_count: 0,
            open_count: 0,
            flags: 0,
            event_nr: 0,
            padding: 0,
            dev: 0,
            name: [0; 128],
            uuid: [0; 129],
            data: [0; 7],
        }
    }
}

/// The size in bytes
fn get_size(dev_path: &str) -> Result<u64> {
    let dev = Device::new_from_devname(dev_path)
        .map_err(|e| log_error_errno!(e, "Failed to create device from '{dev_path}'"))?;
    let size = dev
        .sysattr_u64("size")
        .map_err(|e| log_error_errno!(e, "Failed to get device size for '{dev_path}'"))?;
    // This attribute is in sectors, whatever the block size of the device.
    size.checked_mul(SECTOR_SIZE).ok_or_else(|| {
        log_error_synthetic!(Errno::EOVERFLOW, "Device size overflow for '{dev_path}'")
    })
}

/// Sends the header with the payload right behind it.
fn dm_ioctl_run(name: &str, cmd: libc::Ioctl, mut dm: DmIoctl, payload: &[u8]) -> Result {
    let size = HEADER + payload.len();
    dm.data_size = u32::try_from(size)
        .map_err(|_e| log_error_synthetic!(Errno::EOVERFLOW, "DM ioctl data too large."))?;
    if !payload.is_empty() {
        dm.data_start = HEADER as u32;
    }
    if name.len() >= dm.name.len() {
        return Err(log_error_synthetic!(
            Errno::ENAMETOOLONG,
            "DM device name too long: {name}"
        ));
    }
    dm.name[..name.len()].copy_from_slice(name.as_bytes());

    // u64 for the sake of alignment.
    let mut buffer = vec![0u64; size.div_ceil(8)];
    let p = buffer.as_mut_ptr();
    // SAFETY: the buffer is aligned for the header, and large enough for both parts.
    unsafe { p.cast::<DmIoctl>().write(dm) };
    // SAFETY: as above.
    let rest = unsafe { p.cast::<u8>().add(HEADER) };
    // SAFETY: as above, and the payload is not part of the buffer.
    unsafe { rest.copy_from_nonoverlapping(payload.as_ptr(), payload.len()) };

    let flags = OFlag::O_RDWR | OFlag::O_CLOEXEC;
    let fd = open("/dev/mapper/control", flags, Mode::empty())
        .map_err(|e| log_error_errno!(e, "Failed to open /dev/mapper/control"))?;
    // SAFETY: the kernel reads and writes no more than `data_size`, which the buffer has.
    match Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), cmd, p) }) {
        Ok(_) => Ok(()),
        Err(e @ Errno::ENXIO) if cmd == DM_DEV_REMOVE => {
            log_debug_errno!(e, "Device \"{name}\" is already inactive, ignoring");
            Ok(())
        }
        Err(e) => Err(log_error_errno!(e, "DM ioctl failed")),
    }
}

fn dm_clone_create(name: &str) -> Result {
    dm_ioctl_run(name, DM_DEV_CREATE, DmIoctl::new(), &[]).map_err(|e| {
        if e == Errno::EEXIST {
            log_full_errno_field!(LOG_ERR, e, "Device '/dev/mapper/{name}' already exists.")
        } else {
            log_error_errno!(e, "Failed to create DM device '{name}'")
        }
    })
}

/// A struct `dm_target_spec`, with the parameters behind it
fn target_spec(size_sectors: u64, target_params: &str) -> Result<Vec<u8>> {
    const TARGET_SPEC: usize = 40;
    let size = (TARGET_SPEC + target_params.len() + 1).next_multiple_of(8);
    let next = u32::try_from(size)
        .map_err(|_e| log_error_synthetic!(Errno::EOVERFLOW, "DM target parameters too long."))?;

    let mut spec = Vec::with_capacity(size);
    spec.extend(0u64.to_ne_bytes()); // sector_start
    spec.extend(size_sectors.to_ne_bytes());
    spec.extend(0i32.to_ne_bytes()); // status
    spec.extend(next.to_ne_bytes());
    spec.extend(b"clone\0\0\0\0\0\0\0\0\0\0\0");
    spec.extend(target_params.bytes());
    spec.resize(size, 0);
    Ok(spec)
}

fn dm_clone_load_table(name: &str, size_sectors: u64, target_params: &str) -> Result {
    let dm = DmIoctl {
        target_count: 1,
        ..DmIoctl::new()
    };
    let spec = target_spec(size_sectors, target_params)?;
    dm_ioctl_run(name, DM_TABLE_LOAD, dm, &spec)
}

fn dm_clone_activate(name: &str) -> Result {
    dm_ioctl_run(name, DM_DEV_SUSPEND, DmIoctl::new(), &[])
}

pub fn dm_clone_create_device(
    name: &str,
    source_dev: &str,
    dest_dev: &str,
    metadata_dev: &str,
    region_size_bytes: u64,
) -> Result {
    let size_sectors = get_size(source_dev)? / SECTOR_SIZE;

    // The 1 is the number of regions that are copied at once. The kernel splits this at whitespace, which is not in there:
    // the paths were checked.
    let target_params = format!(
        "{metadata_dev} {dest_dev} {source_dev} {} 1 no_hydration",
        region_size_bytes / SECTOR_SIZE
    );

    dm_clone_create(name)?;
    let r = dm_clone_load_table(name, size_sectors, &target_params)
        .and_then(|()| dm_clone_activate(name));
    if r.is_err() {
        let _ = dm_clone_remove_device_deferred(name);
        return r;
    }
    log_info!("Device {name} active.");
    Ok(())
}

pub fn dm_clone_send_message(name: &str, message: &str) -> Result {
    // A struct dm_target_msg, whose first field is the sector 0.
    let payload = [&0u64.to_ne_bytes(), message.as_bytes(), b"\0"].concat();
    dm_ioctl_run(name, DM_TARGET_MSG, DmIoctl::new(), &payload)
}

fn dm_clone_remove_device_full(name: &str, flags: u32) -> Result {
    let dm = DmIoctl {
        flags,
        ..DmIoctl::new()
    };
    dm_ioctl_run(name, DM_DEV_REMOVE, dm, &[])
}

pub fn dm_clone_remove_device(name: &str) -> Result {
    dm_clone_remove_device_full(name, 0)?;
    log_info!("Device {name} inactive.");
    Ok(())
}

pub fn dm_clone_remove_device_deferred(name: &str) -> Result {
    dm_clone_remove_device_full(name, DM_DEFERRED_REMOVE)?;
    log_info!("Device {name} marked for deferred removal.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_target_says_where_the_next_one_is() {
        let spec = target_spec(65536, "/dev/a /dev/b /dev/c 8 1 no_hydration").unwrap();
        assert_eq!(spec.len(), 40 + 40);
        assert_eq!(spec[8..16], 65536u64.to_ne_bytes());
        assert_eq!(spec[20..24], 80u32.to_ne_bytes());
        assert_eq!(&spec[24..30], b"clone\0");
        assert_eq!(&spec[40..], b"/dev/a /dev/b /dev/c 8 1 no_hydration\0\0\0");
    }
}
