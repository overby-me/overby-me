//! `src/hid_linux.c` and `src/hid.c`: tokens at the USB port, which the kernel gives reports of in `/dev/hidraw*`

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::time::Duration;

use nix::errno::Errno;
use nix::fcntl::{Flock, FlockArg};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use sd_basic::log_debug;
use sd_device::{Device, DeviceEnumerator};

use super::frame::{REPORT_MAX, Transport};
use crate::DeviceInfo;

/// `struct hidraw_report_descriptor`
#[repr(C)]
struct ReportDescriptor {
    size: u32,
    value: [u8; 4096],
}

nix::ioctl_read!(hidiocgrdescsize, b'H', 0x01, libc::c_int);
nix::ioctl_read!(hidiocgrdesc, b'H', 0x02, ReportDescriptor);

fn open_device(path: &str) -> Option<File> {
    let f = File::options()
        .read(true)
        .write(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOCTTY)
        .open(path);
    match f.and_then(|f| Ok((f.metadata()?.file_type().is_char_device(), f))) {
        Ok((true, f)) => Some(f),
        Ok(_) => {
            log_debug!("FIDO2: {path} is not a device.");
            None
        }
        Err(e) => {
            log_debug!("FIDO2: failed to open {path}: {e}");
            None
        }
    }
}

/// What the device says about its reports
fn report_descriptor(f: &File) -> Option<Vec<u8>> {
    let mut size = 0;
    // SAFETY: the number is written.
    unsafe { hidiocgrdescsize(f.as_raw_fd(), &raw mut size) }.ok()?;
    let mut d = Box::new(ReportDescriptor {
        size: size.try_into().ok()?,
        value: [0; 4096],
    });
    let size = usize::try_from(size).ok()?;
    if size > d.value.len() {
        return None;
    }
    // SAFETY: the kernel writes as many bytes as `size` says, and there is room for them.
    unsafe { hidiocgrdesc(f.as_raw_fd(), &raw mut *d) }.ok()?;
    Some(d.value[..size].to_vec())
}

/// The items of a report descriptor: type and tag, then the value. `None` in place of one that does not make sense, and that is the
/// last.
fn items(mut descriptor: &[u8]) -> impl Iterator<Item = Option<(u8, u32)>> {
    std::iter::from_fn(move || {
        let (first, rest) = descriptor.split_first()?;
        descriptor = &[];
        let key = first & 0xfc;
        // One with 4 bytes is refused as well.
        let size = usize::from(first & 3);
        if key & 0xf0 == 0xf0 || size == 3 || size > rest.len() {
            return Some(None);
        }
        let (value, rest) = rest.split_at(size);
        descriptor = rest;
        let value = value.iter().rev().fold(0, |n, b| n << 8 | u32::from(*b));
        Some(Some((key, value)))
    })
}

const USAGE_PAGE: u8 = 0x04;
const REPORT_COUNT: u8 = 0x94;
const INPUT: u8 = 0x80;
const OUTPUT: u8 = 0x90;

/// Whether the last usage page is the one of the FIDO alliance
fn is_fido(descriptor: &[u8]) -> bool {
    let items: Option<Vec<_>> = items(descriptor).collect();
    items.is_some_and(|items| {
        items
            .iter()
            .rfind(|(key, _)| *key == USAGE_PAGE)
            .is_some_and(|(_, page)| *page == 0xf1d0)
    })
}

/// How long the reports from and to the device are
fn report_sizes(descriptor: &[u8]) -> Option<(usize, usize)> {
    let (mut count, mut input, mut output) = (0, 0, 0);
    for item in items(descriptor) {
        match item? {
            (REPORT_COUNT, n) => count = n,
            (INPUT, _) => input = count,
            (OUTPUT, _) => output = count,
            _ => {}
        }
    }
    (input != 0 && output != 0).then_some((input as usize, output as usize))
}

/// A device in use
pub struct Hid {
    file: Flock<File>,
    in_size: usize,
    out_size: usize,
}

impl Hid {
    /// Waits up to 21 seconds if somebody else is using it.
    pub fn open(path: &str) -> Option<Self> {
        let mut retries = 0;
        let file = 'reopen: loop {
            let mut f = open_device(path)?;
            let mut waited = false;
            loop {
                f = match Flock::lock(f, FlockArg::LockExclusiveNonblock) {
                    Ok(f) if !waited => break 'reopen f,
                    // The other one may have left something unread behind.
                    Ok(_) => continue 'reopen,
                    Err((f, Errno::EWOULDBLOCK)) if retries < 20 => f,
                    Err((_, e)) => {
                        log_debug!("FIDO2: failed to lock {path}: {e}");
                        return None;
                    }
                };
                waited = true;
                retries += 1;
                std::thread::sleep(Duration::from_millis(100 * retries));
            }
        };
        let (in_size, out_size) = report_descriptor(&file)
            .and_then(|d| report_sizes(&d))
            .unwrap_or((REPORT_MAX, REPORT_MAX));
        Some(Self {
            file,
            in_size,
            out_size,
        })
    }
}

impl Transport for Hid {
    fn report_sizes(&self) -> (usize, usize) {
        (self.in_size, self.out_size)
    }

    fn read(&mut self, report: &mut [u8]) -> Option<()> {
        let mut fds = [PollFd::new(self.file.as_fd(), PollFlags::POLLIN)];
        let r = poll(&mut fds, PollTimeout::NONE)
            .map_err(std::io::Error::from)
            .and_then(|_| (&*self.file).read(report));
        match r {
            Ok(n) if n == report.len() => Some(()),
            Ok(n) => {
                log_debug!(
                    "FIDO2: read a report of {n} bytes instead of {}.",
                    report.len()
                );
                None
            }
            Err(e) => {
                log_debug!("FIDO2: failed to read from the device: {e}");
                None
            }
        }
    }

    fn write(&mut self, report: &[u8]) -> Option<()> {
        match (&*self.file).write(report) {
            Ok(n) if n == report.len() => Some(()),
            Ok(n) => {
                log_debug!("FIDO2: wrote {n} bytes of a report of {}.", report.len());
                None
            }
            Err(e) => {
                log_debug!("FIDO2: failed to write to the device: {e}");
                None
            }
        }
    }
}

/// The bus and the name in the `uevent` file of a HID device
fn parse_uevent(uevent: &str) -> Option<(u16, &str)> {
    let lines = || uevent.split('\n').take_while(|l| !l.is_empty());
    let bus = lines()
        .filter_map(|l| l.strip_prefix("HID_ID="))
        .find_map(|id| {
            let mut parts = id.split(':').map(|n| u32::from_str_radix(n, 16).ok());
            let [bus, _vendor, _product] = [parts.next()??, parts.next()??, parts.next()??];
            u16::try_from(bus).ok()
        })?;
    Some((bus, lines().find_map(|l| l.strip_prefix("HID_NAME="))?))
}

fn device_info(d: &Device) -> Option<DeviceInfo> {
    const BUS_USB: u16 = 3;

    let path = d.devname().ok()?;
    if !report_descriptor(&open_device(&path)?).is_some_and(|r| is_fido(&r)) {
        return None;
    }
    let uevent = d
        .parent_with_subsystem_devtype("hid", None)
        .and_then(|p| p.sysattr_value("uevent"))
        .ok()?;
    let (BUS_USB, name) = parse_uevent(&uevent)? else {
        log_debug!("FIDO2: {path} is not at an USB port, ignoring.");
        return None;
    };
    let usb = d.parent_with_subsystem_devtype("usb", Some("usb_device"));
    let attribute = |a| usb.as_ref().ok()?.sysattr_value(a).ok();
    let (manufacturer, product) = match (attribute("manufacturer"), attribute("product")) {
        (None, None) => (None, Some(name.to_owned())),
        r => r,
    };
    Some(DeviceInfo {
        path,
        manufacturer: manufacturer.unwrap_or_default(),
        product: product.unwrap_or_default(),
    })
}

/// The tokens that are there. That includes those with the predecessor of FIDO2 only.
pub fn devices() -> impl Iterator<Item = DeviceInfo> {
    let mut e = DeviceEnumerator::new();
    e.add_match_subsystem("hidraw", true);
    e.allow_uninitialized();
    if let Err(e) = e.scan_devices() {
        log_debug!("FIDO2: failed to look for devices: {e}");
    }
    e.devices().into_iter().filter_map(|d| device_info(&d))
}

#[cfg(test)]
#[path = "../tests/hid.rs"]
mod tests;
