//! `src/journal/journald-kmsg.c`: messages of the kernel, and forwarding to its buffer.

use std::io::IoSlice;
use std::os::fd::{AsRawFd, OwnedFd};
use std::rc::Rc;
use std::sync::OnceLock;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use nix::sys::uio::writev;
use sd_basic::errno::errno_is_transient;
use sd_basic::escape::{UnescapeFlags, cunescape_bytes};
use sd_basic::fd_util::accmode_to_string;
use sd_basic::log::*;
use sd_basic::parse_util::safe_atou64;
use sd_basic::process_util::{getpid_cached, pid_is_valid};
use sd_basic::sd_messages::SD_MESSAGE_JOURNAL_MISSED;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error, log_error_errno, log_full_errno,
};
use sd_device::Device;
use sd_event::{Fired, PRIORITY_NORMAL, SourceId};
use sd_journal::{log_ratelimit_full, log_ratelimit_full_errno};

use crate::console::header;
use crate::manager::*;
use crate::sync::sync_req_revalidate_by_timestamp;
use crate::syslog::{syslog_fixup_facility, syslog_parse_identifier};

/// Maximum number of extra fields we'll import from the kernel
const N_IOVEC_KERNEL_FIELDS: usize = 64;
/// Maximum number of links of a device
const N_IOVEC_UDEV_FIELDS: usize = 32;

const EPOLLIN: u32 = libc::EPOLLIN as u32;
const EPOLLERR: u32 = libc::EPOLLERR as u32;

pub fn manager_forward_kmsg(
    m: &Manager,
    priority: i32,
    identifier: Option<&[u8]>,
    message: &[u8],
    ucred: Option<&libc::ucred>,
) {
    if log_pri(priority) > m.config.max_level_kmsg {
        return;
    }
    let Some(fd) = &m.dev_kmsg_fd else { return };

    // Never allow the facility of the kernel, no matter where the message comes from.
    let header_priority = format!("<{}>", syslog_fixup_facility(priority));
    let header = header(identifier, ucred);
    let iovec = [header_priority.as_bytes(), &header, cstring(message), b"\n"].map(IoSlice::new);
    if let Err(e) = writev(fd, &iovec) {
        log_debug_errno!(e, "Failed to write to /dev/kmsg for logging, ignoring");
    }
}

fn is_us(identifier: Option<&[u8]>, pid: libc::pid_t) -> bool {
    static NAME: OnceLock<String> = OnceLock::new();
    pid_is_valid(pid)
        && pid == getpid_cached()
        && identifier == Some(NAME.get_or_init(program_name).as_bytes())
}

/// Takes a number from the front of `p`, up to the next comma.
fn take_number(p: &mut &[u8]) -> Option<u64> {
    let e = p.iter().position(|c| *c == b',')?;
    let n = safe_atou64(std::str::from_utf8(&p[..e]).ok()?).ok()?;
    *p = &p[e + 1..];
    Some(n)
}

/// ` KEY=value` lines after the message, as `_KERNEL_KEY=value`. `None` if the last one is not complete.
fn parse_fields(mut k: &[u8]) -> Option<Vec<Vec<u8>>> {
    let mut fields = Vec::new();
    while fields.len() < N_IOVEC_KERNEL_FIELDS
        && let Some(rest) = k.strip_prefix(b" ")
    {
        let e = rest.iter().position(|c| *c == b'\n')?;
        let Ok(value) = cunescape_bytes(cstring(&rest[..e]), UnescapeFlags::RELAX) else {
            break;
        };
        fields.push([b"_KERNEL_", cstring(&value)].concat());
        k = &rest[e + 1..];
    }
    Some(fields)
}

fn add_udev_fields(iovec: &mut Fields, device: &str) {
    let Ok(d) = Device::new_from_device_id(device) else {
        return;
    };
    if let Ok(g) = d.devname() {
        iovec.push_field("_UDEV_DEVNODE", g.as_bytes());
    }
    if let Ok(g) = d.sysname() {
        iovec.push_field("_UDEV_SYSNAME", g.as_bytes());
    }
    for link in d.devlinks().iter().take(N_IOVEC_UDEV_FIELDS) {
        iovec.push_field("_UDEV_DEVLINK", link.as_bytes());
    }
}

/// `priority,sequence number,time stamp,flags and whatever else;message`, and lines with fields. The time is
/// CLOCK_BOOTTIME.
pub fn dev_kmsg_record(m: &mut Manager, mut p: &[u8]) {
    let Some(priority) = take_number(&mut p)
        .and_then(|n| i32::try_from(n).ok())
        .filter(|n| *n <= 999)
    else {
        return;
    };

    if m.config.forward_to_kmsg && log_fac(priority) != libc::LOG_KERN {
        return;
    }

    let Some(serial) = take_number(&mut p) else {
        return;
    };
    if let Some(kernel_seqnum) = &m.kernel_seqnum {
        let expected = kernel_seqnum.get(0);
        if serial < expected {
            // Read already
            return;
        }
        if serial > expected {
            let message = format!("Missed {} kernel messages", serial - expected);
            manager_driver_message(m, 0, Some(SD_MESSAGE_JOURNAL_MISSED), &message, &[]);
        }
        // The next one that is expected: this way a first message with serial 0 is nothing special.
        if let Some(kernel_seqnum) = &m.kernel_seqnum {
            kernel_seqnum.set(0, serial.wrapping_add(1));
        }
    }

    let Some(usec) = take_number(&mut p) else {
        return;
    };
    let Some(e) = p.iter().position(|c| *c == b';') else {
        return;
    };
    let p = &p[e + 1..];

    let Some(e) = p.iter().position(|c| *c == b'\n') else {
        return;
    };
    let mut message = cstring(&p[..e]);
    let Some(fields) = parse_fields(&p[e + 1..]) else {
        return;
    };

    let mut iovec = Fields::new();
    let mut kernel_device = None;
    for f in &fields {
        if let Some(d) = f.strip_prefix(b"_KERNEL_DEVICE=") {
            kernel_device = std::str::from_utf8(d).ok();
        }
        iovec.push(f);
    }
    if let Some(d) = kernel_device {
        add_udev_fields(&mut iovec, d);
    }

    iovec.push_fmt(format_args!("_SOURCE_BOOTTIME_TIMESTAMP={usec}"));
    // The historical name, which others use
    iovec.push_fmt(format_args!("_SOURCE_MONOTONIC_TIMESTAMP={usec}"));
    iovec.push(b"_TRANSPORT=kernel");
    iovec.push_fmt(format_args!("PRIORITY={}", log_pri(priority)));
    iovec.push_fmt(format_args!("SYSLOG_FACILITY={}", log_fac(priority)));

    let mut context = None;
    let mut saved_log_max_level = None;
    if log_fac(priority) == libc::LOG_KERN {
        iovec.push(b"SYSLOG_IDENTIFIER=kernel");
    } else {
        let (n, identifier, pid) = syslog_parse_identifier(message);
        message = &message[n..];

        // Messages of our own must not cause new ones, or this would never end.
        if is_us(identifier.as_deref(), pid) {
            if !m.kmsg_own_ratelimit.below() {
                return;
            }
            context = m.my_context;
            saved_log_max_level = Some(log_set_max_level(LOG_NULL));
        }

        if let Some(i) = identifier {
            iovec.push_field("SYSLOG_IDENTIFIER", &i);
        }
        if pid_is_valid(pid) {
            iovec.push_fmt(format_args!("SYSLOG_PID={pid}"));
        }
    }

    if let Ok(message) = cunescape_bytes(message, UnescapeFlags::RELAX) {
        iovec.push_field("MESSAGE", cstring(&message));
    }

    manager_dispatch_message(m, &iovec.slices(), context, None, priority, 0);

    if let Some(level) = saved_log_max_level {
        log_set_max_level(level);
    }

    m.dev_kmsg_timestamp = usec;
    sync_req_revalidate_by_timestamp(m);
}

/// Whether there was a record.
fn manager_read_dev_kmsg(m: &mut Manager) -> Result<bool> {
    let Some(fd) = &m.dev_kmsg_fd else {
        return Ok(false);
    };
    // The limit of the kernel is 8K per record.
    let mut buffer = [0; 8192];
    match nix::unistd::read(fd, &mut buffer) {
        Ok(0) => Ok(false),
        Ok(l) => {
            dev_kmsg_record(m, &buffer[..l]);
            Ok(true)
        }
        // EPIPE: records were overwritten before we read them.
        Err(e) if errno_is_transient(e) || e == Errno::EPIPE => Ok(false),
        Err(e) => Err(log_ratelimit_full_errno!(
            LOG_ERR,
            e,
            "Failed to read from /dev/kmsg"
        )),
    }
}

pub fn manager_flush_dev_kmsg(m: &mut Manager) -> Result {
    if m.dev_kmsg_fd.is_none() || !m.config.read_kmsg {
        return Ok(());
    }
    log_debug!("Flushing /dev/kmsg...");
    while manager_read_dev_kmsg(m)? {}
    Ok(())
}

fn dispatch_dev_kmsg(m: &mut Manager, revents: u32) -> Result {
    if revents & EPOLLERR != 0 {
        log_ratelimit_full!(LOG_WARNING, "/dev/kmsg buffer overrun, some messages lost.");
    }
    if revents & EPOLLIN == 0 {
        log_error!("Got invalid event from epoll for /dev/kmsg: {revents:x}");
    }
    manager_read_dev_kmsg(m).map(drop)
}

pub fn manager_open_dev_kmsg(m: &mut Manager) -> Result {
    let mode = OFlag::O_CLOEXEC
        | OFlag::O_NONBLOCK
        | OFlag::O_NOCTTY
        | if m.config.read_kmsg {
            OFlag::O_RDWR
        } else {
            OFlag::O_WRONLY
        };

    let fd: OwnedFd = match open("/dev/kmsg", mode, Mode::empty()) {
        Ok(fd) => fd,
        Err(e) => {
            log_full_errno!(
                if e == Errno::ENOENT {
                    LOG_DEBUG
                } else {
                    LOG_WARNING
                },
                e,
                "Failed to open /dev/kmsg for {} access, ignoring",
                accmode_to_string(mode).unwrap_or("unknown")
            );
            return Ok(());
        }
    };

    if m.config.read_kmsg {
        let handler = Rc::new(|m: &mut Manager, _: SourceId, fired: Fired| match fired {
            Fired::Io { revents, .. } => dispatch_dev_kmsg(m, revents),
            _ => Ok(()),
        });
        let es = m
            .event
            .add_io(fd.as_raw_fd(), EPOLLIN, handler)
            .map_err(|e| log_error_errno!(e, "Failed to add /dev/kmsg fd to event loop"))?;
        if let Err(e) = m.event.set_priority(es, PRIORITY_NORMAL + 5) {
            m.event.remove(es);
            return Err(log_error_errno!(
                e,
                "Failed to adjust priority of kmsg event source"
            ));
        }
        m.dev_kmsg_event_source = Some(es);
    }
    m.dev_kmsg_fd = Some(fd);
    Ok(())
}

/// Remembers the message read last in a mapped file. It outlives us, but not a reboot.
pub fn manager_open_kernel_seqnum(m: &mut Manager) -> Result {
    if m.config.read_kmsg {
        let map = manager_map_seqnum_file(m, "kernel-seqnum", 1)
            .map_err(|e| log_error_errno!(e, "Failed to map kernel seqnum file"))?;
        m.kernel_seqnum = Some(map);
    }
    Ok(())
}

pub fn manager_reopen_dev_kmsg(m: &mut Manager, old_read_kmsg: bool) -> Result {
    if m.dev_kmsg_fd.is_none() {
        return manager_open_dev_kmsg(m);
    }
    if m.config.read_kmsg == old_read_kmsg {
        return Ok(());
    }

    if !m.config.read_kmsg {
        // Take what is there before turning this off.
        m.config.read_kmsg = true;
        let _ = manager_flush_dev_kmsg(m);
        m.config.read_kmsg = false;

        // When it is turned on again there should be no warning that messages were lost.
        m.kernel_seqnum = None;
        let _ = manager_unlink_seqnum_file(m, "kernel-seqnum");
    }

    m.event.drop_source(&mut m.dev_kmsg_event_source);
    m.dev_kmsg_fd = None;

    manager_open_dev_kmsg(m)?;
    manager_open_kernel_seqnum(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_have_numbers_in_front() {
        let mut p = &b"6,1234,x,-;hello\n"[..];
        assert_eq!(
            (
                take_number(&mut p),
                take_number(&mut p),
                take_number(&mut p)
            ),
            (Some(6), Some(1234), None)
        );
        assert_eq!(p, b"x,-;hello\n");
    }

    #[test]
    fn fields_follow_the_message() {
        assert_eq!(
            parse_fields(b" SUBSYSTEM=pci\n DEVICE=+pci:0000\\x3a00\n"),
            Some(vec![
                b"_KERNEL_SUBSYSTEM=pci".into(),
                b"_KERNEL_DEVICE=+pci:0000:00".into()
            ])
        );
        assert_eq!(parse_fields(b""), Some(vec![]));
        assert_eq!(parse_fields(b"SUBSYSTEM=pci\n"), Some(vec![]));
        assert_eq!(parse_fields(b" SUBSYSTEM=pci"), None);
    }
}
