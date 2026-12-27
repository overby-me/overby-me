//! `src/login/logind-session-device.c`: devices that the controller of a session uses. They are taken away from it when
//! the session goes to the background.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};

use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use sd_basic::daemon_util::{notify_push_fd, notify_remove_fd_warn};
use sd_basic::{Errno, Result, log_error, log_warning_errno};
use sd_device::Device as SdDevice;

use crate::logind::{DeviceId, Manager, SessionId};
use crate::logind_core::manager_process_seat_device;
use crate::logind_seat::seat_complete_switch;
use crate::logind_session::session_is_active;
use crate::logind_session_dbus::session_bus_path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceType {
    Drm,
    Evdev,
    Hidraw,
}

pub struct SessionDevice {
    pub device: DeviceId,
    pub node: String,
    pub fd: Option<OwnedFd>,
    pub type_: DeviceType,
    pub active: bool,
    /// The service manager has a copy of the descriptor.
    pub pushed_fd: bool,
}

#[derive(Clone, Copy)]
enum Notification {
    Resume,
    TryPause,
    Pause,
    Release,
}

fn session_device_notify(
    m: &Manager,
    s: SessionId,
    dev: libc::dev_t,
    type_: Notification,
) -> Result {
    let session = &m[s];
    let (Some(controller), Some(sd)) = (&session.controller, session.devices.get(&dev)) else {
        return Ok(());
    };

    let bus = m.bus()?;
    let member = if matches!(type_, Notification::Resume) {
        "ResumeDevice"
    } else {
        "PauseDevice"
    };
    let mut message = bus.new_signal(
        &session_bus_path(session),
        "org.freedesktop.login1.Session",
        member,
    )?;
    message.set_destination(controller)?;

    let (major, minor) = (libc::major(dev), libc::minor(dev));
    let t = match type_ {
        Notification::Resume => {
            let fd = sd.fd.as_ref().ok_or(Errno::EBADF)?;
            message.append_args(&(major, minor, fd.as_fd()))?;
            return bus.send(message).map(drop);
        }
        Notification::TryPause => "pause",
        Notification::Pause => "force",
        Notification::Release => "gone",
    };
    message.append_args(&(major, minor, t))?;
    bus.send(message).map(drop)
}

nix::ioctl_write_int!(eviocrevoke, b'E', 0x91);
nix::ioctl_write_int!(hidiocrevoke, b'H', 0x0d);
nix::ioctl_none!(drm_ioctl_set_master, b'd', 0x1e);
nix::ioctl_none!(drm_ioctl_drop_master, b'd', 0x1f);

fn log_revoke(e: Errno, what: &str, warned: &AtomicBool) {
    if e == Errno::EINVAL {
        log_warning_errno!(
            e,
            "Kernel does not support {what}-revocation, continuing without revoking device access"
        );
        warned.store(true, Ordering::Relaxed);
    } else if e != Errno::ENODEV {
        log_warning_errno!(
            e,
            "Failed to revoke {what} device, continuing without revoking device access"
        );
    }
}

fn sd_eviocrevoke(fd: BorrowedFd<'_>) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !WARNED.load(Ordering::Relaxed)
        // SAFETY: the argument is a number.
        && let Err(e) = unsafe { eviocrevoke(fd.as_raw_fd(), 0) }
    {
        log_revoke(e, "evdev", &WARNED);
    }
}

fn sd_hidiocrevoke(fd: BorrowedFd<'_>) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !WARNED.load(Ordering::Relaxed)
        // SAFETY: the argument is a number.
        && let Err(e) = unsafe { hidiocrevoke(fd.as_raw_fd(), 0) }
    {
        log_revoke(e, "hidraw", &WARNED);
    }
}

fn sd_drmsetmaster(fd: BorrowedFd<'_>) -> Result {
    // SAFETY: there is no argument.
    unsafe { drm_ioctl_set_master(fd.as_raw_fd()) }.map(drop)
}

fn sd_drmdropmaster(fd: BorrowedFd<'_>) {
    // SAFETY: there is no argument.
    let _ = unsafe { drm_ioctl_drop_master(fd.as_raw_fd()) };
}

fn session_device_open(node: &str, type_: DeviceType, active: bool) -> Result<OwnedFd> {
    let flags = OFlag::O_RDWR | OFlag::O_CLOEXEC | OFlag::O_NOCTTY | OFlag::O_NONBLOCK;
    let fd = open(node, flags, Mode::empty())?;
    match type_ {
        // This can fail even if we are the master, which one cannot find out. The caller tries again without.
        DeviceType::Drm if active => sd_drmsetmaster(fd.as_fd())?,
        // Whoever opens the device first is made the master.
        DeviceType::Drm => sd_drmdropmaster(fd.as_fd()),
        DeviceType::Evdev if !active => sd_eviocrevoke(fd.as_fd()),
        DeviceType::Hidraw if !active => sd_hidiocrevoke(fd.as_fd()),
        DeviceType::Evdev | DeviceType::Hidraw => (),
    }
    Ok(fd)
}

fn session_device_start(sd: &mut SessionDevice) -> Result {
    if sd.active {
        return Ok(());
    }
    match sd.type_ {
        DeviceType::Drm => {
            let Some(fd) = &sd.fd else {
                log_error!(
                    "Failed to re-activate DRM fd, as the fd was lost (maybe logind restart went wrong?)"
                );
                return Err(Errno::EBADF);
            };
            // If somebody else is the master the device stays paused.
            sd_drmsetmaster(fd.as_fd())?;
        }
        // Access that was revoked does not come back, but a new descriptor has it.
        DeviceType::Evdev | DeviceType::Hidraw => {
            sd.fd = Some(session_device_open(&sd.node, sd.type_, true)?)
        }
    }
    sd.active = true;
    Ok(())
}

fn session_device_stop(sd: &mut SessionDevice) {
    if !sd.active {
        return;
    }
    match (&sd.fd, sd.type_) {
        (None, DeviceType::Drm) => {
            log_error!(
                "Failed to de-activate DRM fd, as the fd was lost (maybe logind restart went wrong?)"
            );
            return;
        }
        (None, _) => (),
        // The descriptor stays usable, so that what was allocated on the card does not get lost. Becoming the master
        // again takes a capability that the user does not have.
        (Some(fd), DeviceType::Drm) => sd_drmdropmaster(fd.as_fd()),
        // These cannot be used anymore at all, no matter who holds a copy.
        (Some(fd), DeviceType::Evdev) => sd_eviocrevoke(fd.as_fd()),
        (Some(fd), DeviceType::Hidraw) => sd_hidiocrevoke(fd.as_fd()),
    }
    sd.active = false;
}

fn detect_device_type(dev: &SdDevice) -> Option<DeviceType> {
    let is = |subsystem, prefix| {
        dev.in_subsystem(&[subsystem]) == Ok(true)
            && matches!(dev.sysname_startswith(&[prefix]), Ok(Some(_)))
    };
    if is("drm", "card") {
        Some(DeviceType::Drm)
    } else if is("input", "event") {
        Some(DeviceType::Evdev)
    } else if is("hidraw", "hidraw") {
        Some(DeviceType::Hidraw)
    } else {
        None
    }
}

/// Which device it is, if it may be used on the seat of the session.
fn session_device_verify(m: &mut Manager, s: SessionId, dev: libc::dev_t) -> Result<SessionDevice> {
    let p = SdDevice::new_from_devnum('c', dev)?;
    let node = p.devname().map_err(|_missing| Errno::EINVAL)?;

    // Only devices from which access can be taken away again.
    let type_ = detect_device_type(&p).ok_or(Errno::ENODEV)?;
    let d = match type_ {
        // It is the parent that belongs to the seat.
        DeviceType::Evdev => p
            .parent_with_subsystem_devtype("input", None)
            .map_err(|_no_parent| Errno::ENODEV)?,
        DeviceType::Drm | DeviceType::Hidraw => p,
    };

    let sp = d.syspath();
    let device = match m.devices.find(&sp) {
        Some(device) => device,
        None => {
            // The caller can have heard of the device before we did.
            manager_process_seat_device(m, &d)?;
            m.devices.find(&sp).ok_or(Errno::ENODEV)?
        }
    };
    if m[device].seat != m[s].seat {
        return Err(Errno::EPERM);
    }
    Ok(SessionDevice {
        device,
        node,
        fd: None,
        type_,
        active: false,
        pushed_fd: false,
    })
}

pub fn session_device_new(
    m: &mut Manager,
    s: SessionId,
    dev: libc::dev_t,
    open_device: bool,
) -> Result {
    if m[s].seat.is_none() {
        return Err(Errno::EPERM);
    }
    let mut sd = session_device_verify(m, s, dev)?;
    if m[s].devices.contains_key(&dev) {
        return Err(Errno::EEXIST);
    }

    if open_device {
        // In the background the descriptor is without access from the start, but there has to be one.
        sd.active = session_is_active(m, s);
        let fd = match session_device_open(&sd.node, sd.type_, sd.active) {
            // Somebody else may be the master.
            Err(Errno::EINVAL) if sd.active => {
                sd.active = false;
                session_device_open(&sd.node, sd.type_, false)
            }
            r => r,
        };
        sd.fd = Some(fd?);
    }

    m[sd.device].session_devices.insert(0, (s, dev));
    m[s].devices.insert(dev, sd);
    Ok(())
}

fn fd_name(id: &str, dev: libc::dev_t) -> String {
    format!(
        "session-{id}-device-{}-{}",
        libc::major(dev),
        libc::minor(dev)
    )
}

pub fn session_device_free(m: &mut Manager, s: SessionId, dev: libc::dev_t) {
    let session = &mut m[s];
    let Some(sd) = session.devices.get_mut(&dev) else {
        return;
    };
    if sd.pushed_fd {
        let _ = notify_remove_fd_warn(&fd_name(&session.id, dev));
    }
    session_device_stop(sd);
    let _ = session_device_notify(m, s, dev, Notification::Release);

    if let Some(sd) = m[s].devices.shift_remove(&dev) {
        m[sd.device].session_devices.retain(|i| *i != (s, dev));
    }
}

pub fn session_device_complete_pause(m: &mut Manager, s: SessionId, dev: libc::dev_t) {
    let Some(sd) = m[s].devices.get_mut(&dev).filter(|sd| sd.active) else {
        return;
    };
    session_device_stop(sd);

    // The last one completes the switch.
    if m[s].devices.values().any(|sd| sd.active) {
        return;
    }
    if let Some(seat) = m[s].seat {
        seat_complete_switch(m, seat);
    }
}

pub fn session_device_resume_all(m: &mut Manager, s: SessionId) {
    let devices: Vec<libc::dev_t> = m[s].devices.keys().copied().collect();
    for dev in devices {
        let Some(sd) = m[s].devices.get_mut(&dev).filter(|sd| !sd.active) else {
            continue;
        };
        if session_device_start(sd).is_ok() && session_device_save(m, s, dev).is_ok() {
            let _ = session_device_notify(m, s, dev, Notification::Resume);
        }
    }
}

pub fn session_device_pause_all(m: &mut Manager, s: SessionId) {
    let devices: Vec<libc::dev_t> = m[s].devices.keys().copied().collect();
    for dev in devices {
        let Some(sd) = m[s].devices.get_mut(&dev).filter(|sd| sd.active) else {
            continue;
        };
        session_device_stop(sd);
        let _ = session_device_notify(m, s, dev, Notification::Pause);
    }
}

/// Asks the controller, and returns for how many devices.
pub fn session_device_try_pause_all(m: &Manager, s: SessionId) -> usize {
    let mut n_active = 0;
    for (dev, _) in m[s].devices.iter().filter(|(_, sd)| sd.active) {
        let _ = session_device_notify(m, s, *dev, Notification::TryPause);
        n_active += 1;
    }
    n_active
}

/// Gives the service manager a copy of the descriptor, for access to be revocable after a restart. That is done for all
/// kinds of devices, to keep things simple.
pub fn session_device_save(m: &mut Manager, s: SessionId, dev: libc::dev_t) -> Result {
    let session = &mut m[s];
    let Some(sd) = session.devices.get_mut(&dev) else {
        return Err(Errno::ENODEV);
    };
    if sd.pushed_fd {
        return Ok(());
    }
    let fd = sd.fd.as_ref().ok_or(Errno::EBADF)?;
    notify_push_fd(fd.as_fd(), &fd_name(&session.id, dev))?;
    sd.pushed_fd = true;
    Ok(())
}

pub fn session_device_attach_fd(sd: &mut SessionDevice, fd: OwnedFd, active: bool) {
    sd.fd = Some(fd);
    sd.pushed_fd = true;
    sd.active = active;
}
