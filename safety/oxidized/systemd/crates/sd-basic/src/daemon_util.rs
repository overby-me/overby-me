use crate::Result;
use crate::env_util::getenv;
use crate::errno::errno_is_disconnect;
use crate::log::{LOG_DEBUG, LOG_WARNING};
use crate::parse_util::safe_atou;
use crate::sd_daemon::{sd_notify, sd_pid_notify_with_fds};
use crate::time::now;
use std::os::fd::BorrowedFd;
use std::sync::OnceLock;

pub const NOTIFY_READY_MESSAGE: &str = "READY=1\nSTATUS=Processing requests...";
pub const NOTIFY_STOPPING_MESSAGE: &str = "STOPPING=1\nSTATUS=Shutting down...";

/// `notify_start()`: sends the second message when it is dropped.
pub struct NotifyOnDrop(pub &'static str);

pub fn notify_start(start: &str, stop: &'static str) -> NotifyOnDrop {
    let _ = sd_notify(false, start);
    NotifyOnDrop(stop)
}

impl Drop for NotifyOnDrop {
    fn drop(&mut self) {
        let _ = sd_notify(false, self.0);
    }
}

/// Removes descriptors from our store in the service manager.
pub fn notify_remove_fd_warn(name: &str) -> Result {
    match sd_notify(false, &format!("FDSTOREREMOVE=1\nFDNAME={name}")) {
        Ok(_) => Ok(()),
        Err(e) => {
            let level = if errno_is_disconnect(e) {
                LOG_DEBUG
            } else {
                LOG_WARNING
            };
            Err(log_full_errno!(
                level,
                e,
                "Failed to remove file descriptor \"{name}\" from the store, ignoring"
            ))
        }
    }
}

/// Stores a descriptor, in place of those with the same name. Returns false if there is no service
/// manager to tell.
pub fn notify_push_fd(fd: BorrowedFd<'_>, name: &str) -> Result<bool> {
    let _ = notify_remove_fd_warn(name);
    sd_pid_notify_with_fds(0, false, &format!("FDSTORE=1\nFDNAME={name}"), &[fd])
}

/// Whether the service manager keeps descriptors for us.
pub fn fdstore_detected() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| match getenv("FDSTORE") {
        Some(e) if !e.is_empty() => safe_atou(&e)
            .inspect_err(|error| {
                log_debug_errno!(error, "Failed to parse 'FDSTORE={e}', ignoring");
            })
            .is_ok_and(|u| u > 0),
        _ => false,
    })
}

pub fn notify_reloading_full(status: Option<&str>) -> Result {
    let status = status.map_or(String::new(), |s| format!("\nSTATUS={s}"));
    let state = format!(
        "RELOADING=1\nMONOTONIC_USEC={}{status}",
        now(libc::CLOCK_MONOTONIC)
    );
    sd_notify(false, &state)
        .map(drop)
        .map_err(|e| log_debug_errno!(e, "Failed to notify service manager for reloading status"))
}

pub fn notify_reloading() -> Result {
    notify_reloading_full(Some("Reloading configuration..."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env_util::set_unset_env;
    use crate::socket_util::{Sockaddr, bind, recvmsg_safe, socket};
    use std::os::fd::AsFd;

    #[test]
    fn push_fd() {
        let path = std::env::temp_dir().join(format!("sd-notify-test-{}", std::process::id()));
        let path = path.to_str().unwrap();
        let receiver = socket(libc::AF_UNIX, libc::SOCK_DGRAM, 0).unwrap();
        bind(
            receiver.as_fd(),
            &Sockaddr::Unix([path.as_bytes(), b"\0"].concat()),
        )
        .unwrap();

        assert_eq!(sd_notify(false, "READY=1"), Ok(false));
        set_unset_env("NOTIFY_SOCKET", Some(path), true).unwrap();
        let null = std::fs::File::open("/dev/null").unwrap();
        assert_eq!(notify_push_fd(null.as_fd(), "foo"), Ok(true));
        set_unset_env("NOTIFY_SOCKET", None, true).unwrap();
        std::fs::remove_file(path).unwrap();

        for (expected, n_fds) in [
            ("FDSTOREREMOVE=1\nFDNAME=foo", 0),
            ("FDSTORE=1\nFDNAME=foo", 1),
        ] {
            let mut buf = [0u8; 256];
            let m = recvmsg_safe(receiver.as_fd(), &mut buf, 256, libc::MSG_DONTWAIT).unwrap();
            assert_eq!((&buf[..m.size], m.fds.len()), (expected.as_bytes(), n_fds));
        }
    }
}
