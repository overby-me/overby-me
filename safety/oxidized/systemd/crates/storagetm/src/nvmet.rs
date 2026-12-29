//! The kernel's NVMe target, which is configured by means of directories in configfs. What is made here is removed
//! again when the objects are dropped.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

use nix::fcntl::{OFlag, open, openat};
use nix::sys::stat::{FileStat, Mode, fstat};
use nix::unistd::{UnlinkatFlags, symlinkat, unlinkat};
use sd_basic::af_list::af_to_ipv4_ipv6;
use sd_basic::env_util::secure_getenv;
use sd_basic::fd_util::format_proc_pid_fd_path;
use sd_basic::fileio::{WriteStringFileFlags, write_string_file_at};
use sd_basic::fs_util::open_mkdir_at;
use sd_basic::id128::{
    Id128, id128_digest, sd_id128_from_string, sd_id128_get_machine,
    sd_id128_get_machine_app_specific,
};
use sd_basic::lock_util::{LockType, lock_generic_with_timeout};
use sd_basic::log::LOG_ERR;
use sd_basic::os_util::parse_os_release;
use sd_basic::path_util::path_extract_filename;
use sd_basic::random_util::random_u64_range;
use sd_basic::recurse_dir::{RecurseDirFlags, readdir_all};
use sd_basic::siphash24::Siphash;
use sd_basic::stat_util::stat_verify_regular;
use sd_basic::time::USEC_PER_SEC;
use sd_basic::{
    Errno, Result, log_debug, log_error_errno, log_full_errno_field, log_info, log_warning_errno,
    log_warning_errno_field,
};
use sd_device::Device;
use sd_shared::log_error_synthetic;

const SUBSYSTEMS: &str = "/sys/kernel/config/nvmet/subsystems";
const PORTS: &str = "/sys/kernel/config/nvmet/ports";
const DIRECTORY: OFlag = OFlag::O_DIRECTORY
    .union(OFlag::O_CLOEXEC)
    .union(OFlag::O_RDONLY);

const fn id128(s: u128) -> Id128 {
    Id128 {
        bytes: s.to_be_bytes(),
    }
}

/// For the serial number, if the device has none.
const SERIAL_APPLICATION: Id128 = id128(0x397f4dbf1ebf466db3cb45b80d495bc1);
/// Any fixed key, to always come to the same port.
const PORT_HASH_KEY: Id128 = id128(0xd10b67b5e2b74a918d6b27b635c19fd9);

/// Every write to configfs is a command, so it must not be split or delayed.
fn write_attribute(dir_fd: BorrowedFd, name: &str, value: &str) -> Result {
    write_string_file_at(dir_fd, name, value, WriteStringFileFlags::DISABLE_BUFFER)
}

/// The names in a directory below `dir_fd`.
fn entries(dir_fd: BorrowedFd) -> Result<Vec<String>> {
    let l = readdir_all(dir_fd, RecurseDirFlags::SORT | RecurseDirFlags::IGNORE_DOT)?;
    Ok(l.into_iter()
        .map(|e| e.name.to_string_lossy().into_owned())
        .collect())
}

fn remove_directory(dir_fd: BorrowedFd, name: &str) -> Result {
    unlinkat(dir_fd, name, UnlinkatFlags::RemoveDir)
}

/// The NVMe specification limits these strings, and the kernel refuses longer ones.
fn truncated(s: &str, max: usize) -> &str {
    &s[..(0..=max.min(s.len()))
        .rev()
        .find(|n| s.is_char_boundary(*n))
        .unwrap_or(0)]
}

pub struct NvmeSubsystem {
    pub name: String,
    pub device: String,
    pub device_stat: FileStat,
    /// Keeps the lock, and the kernel opens the device by its number.
    _device_fd: OwnedFd,
    all_subsystems_fd: OwnedFd,
    our_subsystem_fd: Option<OwnedFd>,
}

impl NvmeSubsystem {
    fn unlink_namespaces(&self, our_subsystem_fd: BorrowedFd) {
        let name = &self.name;
        let namespaces_fd = match openat(our_subsystem_fd, "namespaces", DIRECTORY, Mode::empty()) {
            Ok(fd) => fd,
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to open 'namespaces' directory of subsystem '{name}'"
                );
                return;
            }
        };
        let namespaces = entries(namespaces_fd.as_fd()).unwrap_or_else(|e| {
            log_warning_errno!(
                e,
                "Failed to read 'namespaces' dir of subsystem '{name}', ignoring"
            );
            Vec::new()
        });
        for e in namespaces {
            if let Err(r) = write_attribute(namespaces_fd.as_fd(), &format!("{e}/enable"), "0") {
                log_warning_errno!(
                    r,
                    "Failed to disable namespace '{e}' of NVME subsystem '{name}', ignoring"
                );
            }
            match remove_directory(namespaces_fd.as_fd(), &e) {
                Ok(()) | Err(Errno::ENOENT) => {}
                Err(r) => {
                    log_warning_errno!(
                        r,
                        "Failed to remove namespace '{e}' of NVME subsystem '{name}', ignoring"
                    );
                }
            }
        }
    }
}

impl Drop for NvmeSubsystem {
    fn drop(&mut self) {
        // It has to be closed before its directory can go.
        if let Some(fd) = self.our_subsystem_fd.take() {
            self.unlink_namespaces(fd.as_fd());
        }
        match remove_directory(self.all_subsystems_fd.as_fd(), &self.name) {
            Ok(()) | Err(Errno::ENOENT) => {}
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to remove NVME subsystem '{}', ignoring",
                    self.name
                );
            }
        }
        log_info!("NVME subsystem '{}' removed.", self.name);
    }
}

fn nvme_subsystem_write_metadata(subsystem_fd: BorrowedFd, device: Option<&Device>) {
    let [image_id, image_version, os_id, os_version] =
        parse_os_release(None, ["IMAGE_ID", "IMAGE_VERSION", "ID", "VERSION_ID"])
            .unwrap_or_default();
    let hwmodel = device.and_then(|d| d.model_string().ok());
    let hwserial = device.and_then(|d| d.property_value("ID_SERIAL_SHORT").ok());

    let model =
        secure_getenv("SYSTEMD_NVME_MODEL").or_else(|| match (hwmodel, image_id.or(os_id)) {
            (Some(model), Some(os)) => Some(format!("{model} ({os})")),
            (model, os) => model.or(os),
        });
    if let Some(w) = model
        && let Err(e) = write_attribute(subsystem_fd, "attr_model", truncated(&w, 40))
    {
        log_warning_errno!(e, "Failed to set model of subsystem to '{w}', ignoring");
    }

    let firmware = secure_getenv("SYSTEMD_NVME_FIRMWARE")
        .or(image_version)
        .or(os_version);
    if let Some(w) = firmware {
        let w = truncated(&w, 8);
        if let Err(e) = write_attribute(subsystem_fd, "attr_firmware", w) {
            log_warning_errno!(e, "Failed to set model of subsystem to '{w}', ignoring");
        }
    }

    let serial = secure_getenv("SYSTEMD_NVME_SERIAL")
        .or(hwserial)
        .or_else(|| {
            sd_id128_get_machine_app_specific(SERIAL_APPLICATION)
                .map(|id| id.to_string())
                .map_err(|e| log_warning_errno!(e, "Failed to get machine ID, ignoring"))
                .ok()
        });
    if let Some(w) = serial {
        let w = truncated(&w, 20);
        if let Err(e) = write_attribute(subsystem_fd, "attr_serial", w) {
            log_warning_errno!(e, "Failed to set serial of subsystem to '{w}', ignoring");
        }
    }
}

/// The UUID is a hash of the machine ID and the serial number.
fn nvme_namespace_write_metadata(namespace_fd: BorrowedFd, device: Option<&Device>, node: &str) {
    let mut id = Id128::default();
    if let Some(e) = secure_getenv("SYSTEMD_NVME_UUID") {
        match sd_id128_from_string(&e) {
            Ok(parsed) => id = parsed,
            Err(r) => {
                log_warning_errno_field!(r, "Failed to parse $SYSTEMD_NVME_UUID, ignoring: {e}");
            }
        }
    }
    if id.is_null() {
        let serial = device
            .and_then(|d| d.property_value("ID_SERIAL").or_else(|_| d.devname()).ok())
            .unwrap_or_else(|| node.to_owned());
        let machine_id = sd_id128_get_machine().unwrap_or_else(|e| {
            log_warning_errno!(e, "Failed to get machine ID, ignoring");
            Id128::default()
        });
        id = id128_digest([&machine_id.bytes[..], serial.as_bytes()].concat());
    }
    let uuid = id.to_uuid_string();
    if let Err(e) = write_attribute(namespace_fd, "device_uuid", &uuid) {
        log_warning_errno!(e, "Failed to set uuid of namespace to '{uuid}', ignoring");
    }
}

/// Makes a device available, or a regular file. `fd` is one of the device if it is open already.
pub fn nvme_subsystem_add(
    nqn: &str,
    node: &str,
    fd: Option<OwnedFd>,
    device: Option<&Device>,
) -> Result<NvmeSubsystem> {
    let fname = path_extract_filename(node).inspect_err(|e| {
        log_full_errno_field!(LOG_ERR, *e, "Failed to extract file name from path: {node}");
    })?;
    let name = format!("{nqn}.{fname}");

    let fd = match fd {
        Some(fd) => fd,
        None => {
            let flags = OFlag::O_RDWR | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK;
            open(node, flags, Mode::empty())
                .map_err(|e| log_error_errno!(e, "Failed to open '{node}'"))?
        }
    };
    let st = fstat(&fd).map_err(|e| log_error_errno!(e, "Failed to fstat '{node}'"))?;
    let allocated_device;
    let device = if st.st_mode & libc::S_IFMT != libc::S_IFBLK {
        stat_verify_regular(&st).inspect_err(|e| {
            log_full_errno_field!(
                LOG_ERR,
                *e,
                "Not a block device or regular file, refusing: {node}"
            );
        })?;
        device
    } else if device.is_some() {
        device
    } else {
        allocated_device = Device::new_from_devnum('b', st.st_rdev).map_err(|e| {
            log_error_errno!(e, "Failed to get device information for device '{node}'")
        })?;
        Some(&allocated_device)
    };

    // For as long as we work with it.
    lock_generic_with_timeout(fd.as_fd(), LockType::Bsd, libc::LOCK_EX, 10 * USEC_PER_SEC)
        .map_err(|e| log_error_errno!(e, "Failed to lock block device"))?;

    let subsystems_fd = open(SUBSYSTEMS, DIRECTORY, Mode::empty())
        .map_err(|e| log_error_errno!(e, "Failed to open {SUBSYSTEMS}"))?;
    let new = OFlag::O_EXCL | OFlag::O_RDONLY | OFlag::O_CLOEXEC;
    let subsystem_fd = open_mkdir_at(subsystems_fd.as_fd(), &name, new, 0o777)
        .map_err(|e| log_error_errno!(e, "Failed to create NVME subsystem '{name}'"))?;
    write_attribute(subsystem_fd.as_fd(), "attr_allow_any_host", "1")
        .map_err(|e| log_error_errno!(e, "Failed to set 'attr_allow_any_host' flag"))?;
    nvme_subsystem_write_metadata(subsystem_fd.as_fd(), device);

    let namespace_fd = open_mkdir_at(subsystem_fd.as_fd(), "namespaces/1", new, 0o777)
        .map_err(|e| log_error_errno!(e, "Failed to create NVME namespace '1'"))?;
    nvme_namespace_write_metadata(namespace_fd.as_fd(), device, node);
    // With our PID instead of "self", because others can see it, and then know whose it is.
    let path = format_proc_pid_fd_path(0, fd.as_raw_fd());
    write_attribute(namespace_fd.as_fd(), "device_path", &path)
        .map_err(|e| log_error_errno!(e, "Failed to write 'device_path' attribute"))?;
    write_attribute(namespace_fd.as_fd(), "enable", "1")
        .map_err(|e| log_error_errno!(e, "Failed to write 'enable' attribute"))?;

    Ok(NvmeSubsystem {
        name,
        device: node.to_owned(),
        device_stat: st,
        _device_fd: fd,
        all_subsystems_fd: subsystems_fd,
        our_subsystem_fd: Some(subsystem_fd),
    })
}

pub struct NvmePort {
    /// Both the name of the port in configfs and the TCP port.
    pub portnr: u16,
    pub ip_family: i32,
    port_fd: Option<OwnedFd>,
    ports_fd: OwnedFd,
}

impl NvmePort {
    fn unlink_subsystems(&self, port_fd: BorrowedFd) {
        let portnr = self.portnr;
        let dir_fd = match openat(port_fd, "subsystems", DIRECTORY, Mode::empty()) {
            Ok(fd) => fd,
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to open 'subsystems' dir of port {portnr}, ignoring"
                );
                return;
            }
        };
        let links = entries(dir_fd.as_fd()).unwrap_or_else(|e| {
            log_warning_errno!(
                e,
                "Failed to read 'subsystems' dir of port {portnr}, ignoring"
            );
            Vec::new()
        });
        for e in links {
            match unlinkat(&dir_fd, e.as_str(), UnlinkatFlags::NoRemoveDir) {
                Ok(()) | Err(Errno::ENOENT) => {}
                Err(r) => {
                    log_warning_errno!(
                        r,
                        "Failed to remove 'subsystems' symlink '{e}' of port {portnr}, ignoring"
                    );
                }
            }
        }
    }

    pub fn link_subsystem(&self, subsys: &NvmeSubsystem) -> Result {
        let name = &subsys.name;
        let port_fd = self.port_fd.as_ref().ok_or(Errno::EBADF)?;
        symlinkat(
            format!("{SUBSYSTEMS}/{name}").as_str(),
            port_fd,
            format!("subsystems/{name}").as_str(),
        )
        .map_err(|e| {
            log_error_errno!(
                e,
                "Failed to link subsystem '{name}' to port {}",
                self.portnr
            )
        })
    }

    pub fn unlink_subsystem(&self, subsys: &NvmeSubsystem) -> Result {
        let name = &subsys.name;
        let port_fd = self.port_fd.as_ref().ok_or(Errno::EBADF)?;
        match unlinkat(
            port_fd,
            format!("subsystems/{name}").as_str(),
            UnlinkatFlags::NoRemoveDir,
        ) {
            Ok(()) | Err(Errno::ENOENT) => Ok(()),
            Err(e) => Err(log_error_errno!(
                e,
                "Failed to unlink subsystem '{name}' to port {}",
                self.portnr
            )),
        }
    }
}

impl Drop for NvmePort {
    fn drop(&mut self) {
        if let Some(fd) = self.port_fd.take() {
            self.unlink_subsystems(fd.as_fd());
        }
        match remove_directory(self.ports_fd.as_fd(), &self.portnr.to_string()) {
            Ok(()) | Err(Errno::ENOENT) => {}
            Err(e) => {
                log_warning_errno!(e, "Failed to remove port '{}, ignoring", self.portnr);
            }
        }
    }
}

/// None if there is such a port already.
fn nvme_port_add_portnr(
    ports_fd: BorrowedFd,
    portnr: u16,
    ip_family: i32,
) -> Result<Option<OwnedFd>> {
    let fname = portnr.to_string();
    let new = OFlag::O_EXCL | OFlag::O_RDONLY | OFlag::O_CLOEXEC;
    let port_fd = match open_mkdir_at(ports_fd, &fname, new, 0o777) {
        Ok(fd) => fd,
        Err(Errno::EEXIST) => return Ok(None),
        Err(e) => return Err(log_error_errno!(e, "Failed to create port {portnr}")),
    };
    let address = if ip_family == libc::AF_INET6 {
        "::"
    } else {
        "0.0.0.0"
    };
    for (name, value, what) in [
        (
            "addr_adrfam",
            af_to_ipv4_ipv6(ip_family).unwrap_or_default(),
            "address family",
        ),
        ("addr_trtype", "tcp", "transport type"),
        ("addr_trsvcid", &fname, "IP port"),
        ("addr_traddr", address, "IP address"),
    ] {
        write_attribute(port_fd.as_fd(), name, value)
            .map_err(|e| log_error_errno!(e, "Failed to set {what} on NVME port {portnr}"))?;
    }
    Ok(Some(port_fd))
}

/// A number above the privileged ports, whose lowest bit is the family.
fn port_from_number(n: u64, ip_family: i32) -> u16 {
    let nr = 1024 + (n % (0xffff - 1024)) as u16;
    (nr & !1) | u16::from(ip_family == libc::AF_INET6)
}

fn calculate_start_port(name: &str, ip_family: i32) -> u16 {
    let mut state = Siphash::new(&PORT_HASH_KEY.bytes);
    state.compress_string(name);
    state.compress(ip_family.to_ne_bytes());
    port_from_number(state.finalize(), ip_family)
}

pub fn nvme_port_add(name: &str, ip_family: i32) -> Result<NvmePort> {
    let ports_fd = open(PORTS, DIRECTORY, Mode::empty())
        .map_err(|e| log_error_errno!(e, "Failed to open {PORTS}"))?;
    let mut portnr = calculate_start_port(name, ip_family);
    let mut attempt = 0;
    let port_fd = loop {
        if let Some(fd) = nvme_port_add_portnr(ports_fd.as_fd(), portnr, ip_family)? {
            break fd;
        }
        if attempt > 16 {
            return Err(log_error_synthetic!(
                Errno::EBUSY,
                "Can't find free NVME port after {attempt} attempts."
            ));
        }
        log_debug!("NVME port {portnr} exists already, randomizing port.");
        portnr = port_from_number(random_u64_range(0xffff - 1024), ip_family);
        attempt += 1;
    };
    Ok(NvmePort {
        portnr,
        ip_family,
        port_fd: Some(port_fd),
        ports_fd,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ports() {
        let name = "nqn.2023-10.io.systemd:storagetm.0123456789abcdef0123456789abcdef";
        let (v4, v6) = (
            calculate_start_port(name, libc::AF_INET),
            calculate_start_port(name, libc::AF_INET6),
        );
        assert_eq!((v4 & 1, v6 & 1), (0, 1));
        assert!(v4 >= 1024 && v6 >= 1024);
        assert_eq!(calculate_start_port(name, libc::AF_INET), v4);
        assert_eq!(port_from_number(0, libc::AF_INET), 1024);
        assert_eq!(port_from_number(0xffff - 1025, libc::AF_INET6), 0xffff);
    }

    #[test]
    fn long_strings() {
        assert_eq!(truncated("abc", 8), "abc");
        assert_eq!(truncated("abcdefghij", 8), "abcdefgh");
        assert_eq!(truncated("abcdefgä", 8), "abcdefg");
    }
}
