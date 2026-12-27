//! `src/libsystemd/sd-network/sd-network.c`: what systemd-networkd says about the network as a whole. Not the part about
//! single links.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

use sd_basic::env_file::parse_env_file;
use sd_basic::errno::errno_is_transient;
use sd_basic::inotify_util::{inotify_add_watch, inotify_events, inotify_init1};
use sd_basic::log::LOG_DEBUG;
use sd_basic::{Errno, Result};

/// ENODATA if it is not known.
fn network_get_string(field: &str) -> Result<String> {
    let [s] = parse_env_file("/run/systemd/netif/state", [field])?;
    s.filter(|s| !s.is_empty()).ok_or(Errno::ENODATA)
}

pub fn sd_network_get_operational_state() -> Result<String> {
    network_get_string("OPER_STATE")
}

pub fn sd_network_get_carrier_state() -> Result<String> {
    network_get_string("CARRIER_STATE")
}

pub fn sd_network_get_address_state() -> Result<String> {
    network_get_string("ADDRESS_STATE")
}

pub fn sd_network_get_ipv4_address_state() -> Result<String> {
    network_get_string("IPV4_ADDRESS_STATE")
}

pub fn sd_network_get_ipv6_address_state() -> Result<String> {
    network_get_string("IPV6_ADDRESS_STATE")
}

pub fn sd_network_get_online_state() -> Result<String> {
    network_get_string("ONLINE_STATE")
}

fn network_get_strv(key: &str) -> Result<Vec<String>> {
    let mut l: Vec<String> = Vec::new();
    for word in network_get_string(key)?.split_ascii_whitespace() {
        if !l.iter().any(|w| w == word) {
            l.push(word.into());
        }
    }
    Ok(l)
}

pub fn sd_network_get_dns() -> Result<Vec<String>> {
    network_get_strv("DNS")
}

pub fn sd_network_get_ntp() -> Result<Vec<String>> {
    network_get_strv("NTP")
}

pub fn sd_network_get_search_domains() -> Result<Vec<String>> {
    network_get_strv("DOMAINS")
}

pub fn sd_network_get_route_domains() -> Result<Vec<String>> {
    network_get_strv("ROUTE_DOMAINS")
}

/// `sd_network_monitor`: becomes readable when the state of links changes, also if systemd-networkd starts later.
pub struct NetworkMonitor(OwnedFd);

impl NetworkMonitor {
    /// ENOENT if there is not even a service manager.
    pub fn new() -> Result<Self> {
        let monitor = Self(inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC)?);
        monitor.add_inotify_watch()?;
        Ok(monitor)
    }

    /// The directory with the links, or the closest one that exists.
    fn add_inotify_watch(&self) -> Result<i32> {
        let fd = self.0.as_fd();
        for (path, mask) in [
            (
                "/run/systemd/netif/links/",
                libc::IN_MOVED_TO | libc::IN_DELETE,
            ),
            ("/run/systemd/netif/", libc::IN_CREATE | libc::IN_ISDIR),
        ] {
            match inotify_add_watch(fd, path, mask) {
                Err(Errno::ENOENT) => (),
                r => return r,
            }
        }
        inotify_add_watch(fd, "/run/systemd/", libc::IN_CREATE | libc::IN_ISDIR)
    }

    /// To be called when it is readable.
    pub fn flush(&self) -> Result {
        let mut buffer = vec![0u8; 16 * 1024];
        let n = match nix::unistd::read(&self.0, &mut buffer) {
            Err(e) if errno_is_transient(e) => return Ok(()),
            r => r?,
        };
        for e in inotify_events(&buffer[..n], LOG_DEBUG) {
            if e.mask & libc::IN_ISDIR == 0 {
                continue;
            }
            let wd = self.add_inotify_watch()?;
            if wd != e.wd {
                // SAFETY: a valid descriptor.
                Errno::result(unsafe { libc::inotify_rm_watch(self.0.as_raw_fd(), e.wd) })?;
            }
        }
        Ok(())
    }
}

impl AsFd for NetworkMonitor {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}
