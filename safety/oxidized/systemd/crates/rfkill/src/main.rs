//! systemd-rfkill: `src/rfkill/rfkill.c`

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::process::ExitCode;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, umask};
use sd_basic::errno::errno_is_device_absent;
use sd_basic::escape::cescape;
use sd_basic::fd_util::fd_nonblock;
use sd_basic::fileio::{WriteStringFileFlags, read_one_line_file, write_string_file};
use sd_basic::io_util::fd_wait_for_event;
use sd_basic::log::{LOG_DEBUG, LOG_ERR};
use sd_basic::parse_util::parse_boolean;
use sd_basic::reboot_util::shall_restore_state;
use sd_basic::sd_daemon::{SD_LISTEN_FDS_START, sd_listen_fds};
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, Usec};
use sd_basic::{
    Errno, Result, log_debug, log_error_errno, log_full_errno, log_full_errno_field,
    log_warning_errno,
};
use sd_device::{Device, log_device_debug, log_device_debug_errno};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use systemd_udev::udev_util::device_wait_for_initialization;

/// Changes are only written when we exit, and not at all for devices that are gone by then.
const EXIT_USEC: Usec = 5 * USEC_PER_SEC;

/// `struct rfkill_event`. The kernel leaves out what it added later if there is no room for it.
const RFKILL_EVENT_SIZE: usize = 8;

const RFKILL_OP_ADD: u8 = 0;
const RFKILL_OP_DEL: u8 = 1;
const RFKILL_OP_CHANGE: u8 = 2;

/// `enum rfkill_type`
const RFKILL_TYPES: &[&str] = &[
    "all",
    "wlan",
    "bluetooth",
    "uwb",
    "wimax",
    "wwan",
    "gps",
    "fm",
    "nfc",
];

#[derive(Clone, Copy)]
struct RfkillEvent {
    idx: u32,
    type_: u8,
    op: u8,
    soft: bool,
}

impl RfkillEvent {
    fn from_bytes(b: &[u8]) -> Option<Self> {
        let (idx, rest) = b.split_first_chunk()?;
        let [type_, op, soft, _hard] = *rest.first_chunk()?;
        Some(Self {
            idx: u32::from_ne_bytes(*idx),
            type_,
            op,
            soft: soft != 0,
        })
    }

    fn to_bytes(self) -> [u8; RFKILL_EVENT_SIZE] {
        let mut b = [0; RFKILL_EVENT_SIZE];
        b[..4].copy_from_slice(&self.idx.to_ne_bytes());
        b[4] = self.type_;
        b[5] = self.op;
        b[6] = self.soft.into();
        b
    }

    fn type_name(self) -> Option<&'static str> {
        RFKILL_TYPES.get(usize::from(self.type_)).copied()
    }
}

struct WriteQueueItem {
    rfkill_idx: u32,
    file: String,
    state: bool,
}

/// Saves what is left in the queue in the end, whatever the reason for that is.
struct Context {
    write_queue: Vec<WriteQueueItem>,
    rfkill_fd: OwnedFd,
}

impl Drop for Context {
    fn drop(&mut self) {
        for item in &self.write_queue {
            let _ = save_state_write(&item.file, item.state);
        }
    }
}

fn one_zero(b: bool) -> &'static str {
    if b { "1" } else { "0" }
}

fn save_state_write(file: &str, state: bool) -> Result {
    let flags = WriteStringFileFlags::CREATE
        | WriteStringFileFlags::ATOMIC
        | WriteStringFileFlags::MKDIR_0755;
    write_string_file(file, one_zero(state), flags)
        .map_err(|e| log_error_errno!(e, "Failed to write state file {file}"))?;
    log_debug!("Saved state '{}' to {file}.", one_zero(state));
    Ok(())
}

fn find_device(event: RfkillEvent) -> Result<Device> {
    let sysname = format!("rfkill{}", event.idx);
    let device = Device::new_from_subsystem_sysname("rfkill", &sysname).map_err(|e| {
        let level = if errno_is_device_absent(e) {
            LOG_DEBUG
        } else {
            LOG_ERR
        };
        log_full_errno!(level, e, "Failed to open device '{sysname}'")
    })?;
    let name = device
        .sysattr_safe_string("name")
        .map_err(|e| log_device_debug_errno!(&device, e, "Device has no name, ignoring"))?;
    log_device_debug!(&device, "Operating on rfkill device '{name}'.");
    Ok(device)
}

fn determine_state_file(event: RfkillEvent) -> Result<String> {
    const DIRECTORY: &str = "/var/lib/systemd/rfkill";

    let d = find_device(event)?;
    let device = device_wait_for_initialization(&d, Some("rfkill"), USEC_INFINITY)?;
    let type_ = event.type_name().ok_or(Errno::EINVAL)?;
    Ok(match device.property_value("ID_PATH") {
        Ok(path_id) => format!("{DIRECTORY}/{}:{type_}", cescape(path_id)),
        Err(_) => format!("{DIRECTORY}/{type_}"),
    })
}

impl Context {
    fn load_state(&self, event: RfkillEvent) -> Result {
        if !shall_restore_state() {
            return Ok(());
        }
        let state_file = determine_state_file(event)?;
        let value = match read_one_line_file(&state_file) {
            Ok(value) if !value.is_empty() => value,
            // There is nothing to restore yet, or the file was cut off.
            Ok(_) | Err(Errno::ENOENT) => return save_state_write(&state_file, event.soft),
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to read state file {state_file}"
                ));
            }
        };
        let b = parse_boolean(&value)
            .map_err(|e| log_error_errno!(e, "Failed to parse state file {state_file}"))?;

        let we = RfkillEvent {
            idx: event.idx,
            type_: 0,
            op: RFKILL_OP_CHANGE,
            soft: b,
        };
        let l = nix::unistd::write(&self.rfkill_fd, &we.to_bytes())
            .map_err(|e| log_error_errno!(e, "Failed to restore rfkill state for {}", event.idx))?;
        if l < RFKILL_EVENT_SIZE {
            return Err(log_error_synthetic!(
                Errno::EIO,
                "Couldn't write rfkill event structure, too short (wrote {l} of {RFKILL_EVENT_SIZE} bytes)."
            ));
        }
        log_debug!("Writing struct rfkill_event successful ({l} of {RFKILL_EVENT_SIZE} bytes).");
        log_debug!("Loaded state '{}' from {state_file}.", one_zero(b));
        Ok(())
    }

    fn save_state_queue_remove(&mut self, idx: u32, state_file: Option<&str>) {
        self.write_queue.retain(|item| {
            let obsolete = state_file == Some(&item.file) || idx == item.rfkill_idx;
            if obsolete {
                log_debug!(
                    "Canceled previous save state of '{}' to {}.",
                    one_zero(item.state),
                    item.file
                );
            }
            !obsolete
        });
    }

    fn save_state_queue(&mut self, event: RfkillEvent) -> Result {
        let file = determine_state_file(event)?;
        self.save_state_queue_remove(event.idx, Some(&file));
        self.write_queue.push(WriteQueueItem {
            rfkill_idx: event.idx,
            file,
            state: event.soft,
        });
        Ok(())
    }

    fn save_state_cancel(&mut self, event: RfkillEvent) -> Result {
        let r = determine_state_file(event);
        self.save_state_queue_remove(event.idx, r.as_deref().ok());
        r.map(drop)
    }

    /// Returns whether there may be more, None if there is nothing for the moment.
    fn process_event(&mut self) -> Result<Option<()>> {
        let mut buf = [0; RFKILL_EVENT_SIZE];
        let l = match nix::unistd::read(&self.rfkill_fd, &mut buf) {
            Ok(l) => l,
            Err(Errno::EAGAIN) => return Ok(None),
            Err(e) => return Err(log_error_errno!(e, "Failed to read from /dev/rfkill")),
        };
        let Some(event) = RfkillEvent::from_bytes(&buf[..l]) else {
            return Err(log_error_synthetic!(
                Errno::EIO,
                "Short read of struct rfkill_event: ({l} < {RFKILL_EVENT_SIZE})"
            ));
        };
        log_debug!("Reading struct rfkill_event: got {l} bytes.");

        let RfkillEvent { idx, op, .. } = event;
        let Some(type_) = event.type_name() else {
            log_debug!(
                "An rfkill device of unknown type {} discovered, ignoring.",
                event.type_
            );
            return Ok(Some(()));
        };
        // Whatever goes wrong with one device has been logged, and does not matter to the others.
        match op {
            RFKILL_OP_ADD => {
                log_debug!("A new rfkill device has been added with index {idx} and type {type_}.");
                let _ = self.load_state(event);
            }
            RFKILL_OP_DEL => {
                log_debug!("An rfkill device has been removed with index {idx} and type {type_}");
                let _ = self.save_state_cancel(event);
            }
            RFKILL_OP_CHANGE => {
                log_debug!("An rfkill device has changed state with index {idx} and type {type_}");
                let _ = self.save_state_queue(event);
            }
            _ => log_debug!(
                "Unknown event {op} from /dev/rfkill for index {idx} and type {type_}, ignoring."
            ),
        }
        Ok(Some(()))
    }
}

fn open_rfkill() -> Result<Option<OwnedFd>> {
    let n = sd_listen_fds(false).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to determine whether we got any file descriptors passed"
        )
    })?;
    if n > 1 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Got too many file descriptors."
        ));
    }
    if n == 1 {
        // SAFETY: by the protocol this descriptor is ours, and nothing else in here takes it.
        let fd = unsafe { OwnedFd::from_raw_fd(SD_LISTEN_FDS_START) };
        fd_nonblock(fd.as_fd(), true)
            .map_err(|e| log_error_errno!(e, "Failed to make /dev/rfkill socket non-blocking"))?;
        return Ok(Some(fd));
    }

    let flags = OFlag::O_RDWR | OFlag::O_CLOEXEC | OFlag::O_NOCTTY | OFlag::O_NONBLOCK;
    match open("/dev/rfkill", flags, Mode::empty()) {
        Ok(fd) => Ok(Some(fd)),
        Err(e @ Errno::ENOENT) => {
            log_full_errno_field!(
                LOG_DEBUG,
                e,
                "Missing rfkill subsystem, or no device present, exiting."
            );
            Ok(None)
        }
        Err(e) => Err(log_error_errno!(e, "Failed to open /dev/rfkill")),
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "main_function() hands over the arguments"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    if argv.len() > 1 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "This program requires no arguments."
        ));
    }
    log_setup();
    umask(Mode::from_bits_truncate(0o022));

    let Some(rfkill_fd) = open_rfkill()? else {
        return Ok(0);
    };
    let mut c = Context {
        write_queue: Vec::new(),
        rfkill_fd,
    };
    let mut ready = false;
    loop {
        if c.process_event()?.is_some() {
            continue;
        }
        if !ready {
            // All that was queued when we were started is done.
            if let Err(e) = sd_basic::sd_daemon::sd_notify(false, "READY=1") {
                log_warning_errno!(e, "Failed to send readiness notification, ignoring");
            }
            ready = true;
        }
        match fd_wait_for_event(c.rfkill_fd.as_fd(), libc::POLLIN, EXIT_USEC) {
            Ok(0) => break,
            Ok(_) | Err(Errno::EINTR) => {}
            Err(e) => return Err(log_error_errno!(e, "Failed to poll() on device")),
        }
    }
    log_debug!("All events read and idle, exiting.");
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_layout() {
        let event = RfkillEvent {
            idx: 0x0102_0304,
            type_: 2,
            op: RFKILL_OP_CHANGE,
            soft: true,
        };
        let b = event.to_bytes();
        assert_eq!(b[..4], 0x0102_0304u32.to_ne_bytes());
        assert_eq!(b[4..], [2, 2, 1, 0]);

        let read = RfkillEvent::from_bytes(&b).unwrap();
        assert_eq!(
            (read.idx, read.type_name(), read.op, read.soft),
            (0x0102_0304, Some("bluetooth"), RFKILL_OP_CHANGE, true)
        );
        assert!(RfkillEvent::from_bytes(&b[..7]).is_none());
    }
}
