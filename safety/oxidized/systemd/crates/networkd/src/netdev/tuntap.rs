//! `netdev/tuntap.c`: interfaces whose other end is a program.

use std::fs::OpenOptions;
use std::os::fd::{AsFd, OwnedFd};

use sd_basic::daemon_util::{notify_push_fd, notify_remove_fd_warn};
use sd_basic::errno::errno_of;
use sd_basic::ioctl::{NumberRequest, PointerRequest, ioctl_arg, ioctl_ptr};
use sd_basic::log_struct;
use sd_basic::sd_messages::SD_MESSAGE_SYSTEM_ACCOUNT_REQUIRED;
use sd_basic::socket_util::ifname_valid;
use sd_basic::uid_classification::{gid_is_system, uid_is_system};
use sd_basic::user_util::{strerror_group, strerror_user};
use sd_netlink::linux::{
    ARPHRD_ETHER, ARPHRD_NONE, IFF_DETACH_QUEUE, IFF_MULTI_QUEUE, IFF_NO_PI, IFF_TAP, IFF_TUN,
    IFF_VNET_HDR,
};
use sd_userdb::userdb::{UserDBFlags, groupdb_by_name, userdb_by_name};

use super::{NetDevData, NetDevVTable, netdev_enter_ready, netdev_get};
use crate::prelude::*;

const TUN_DEV: &str = "/dev/net/tun";

#[derive(Default)]
pub struct TunTap {
    pub user_name: Option<String>,
    pub uid: Option<libc::uid_t>,
    pub group_name: Option<String>,
    pub gid: Option<libc::gid_t>,
    pub multi_queue: bool,
    pub packet_info: bool,
    pub vnet_hdr: bool,
    /// The interface has a carrier as long as somebody has the descriptor.
    pub keep_fd: bool,
}

fn fd_name(ifname: &str) -> String {
    format!("tuntap-{ifname}")
}

/// Takes over a descriptor that the service manager kept for us. Hands it back if it is something else.
pub fn manager_add_tuntap_fd(
    m: &mut Manager,
    fd: OwnedFd,
    name: &str,
) -> std::result::Result<(), OwnedFd> {
    let Some(p) = name.strip_prefix("tuntap-") else {
        log_debug!("Received unknown fd ({name}).");
        return Err(fd);
    };
    if !ifname_valid(p) {
        log_debug!("Received tuntap fd with invalid name ({p}).");
        return Err(fd);
    }
    if m.tuntap_fds_by_name.contains_key(p) {
        log_debug_errno!(Errno::EEXIST, "Failed to store tuntap fd");
        return Err(fd);
    }
    m.tuntap_fds_by_name.insert(p.into(), fd);
    Ok(())
}

fn netdev_push_tuntap_fd(m: &mut Manager, netdev: &NetDev, fd: OwnedFd) -> Result {
    let ifname = &*netdev.ifname;
    // Not to be closed before the service manager has the new one.
    let _old = m.tuntap_fds_by_name.remove(ifname);
    if netdev.tuntap()?.keep_fd {
        let _ = notify_push_fd(fd.as_fd(), &fd_name(ifname));
        m.tuntap_fds_by_name.insert(ifname.into(), fd);
    }
    Ok(())
}

fn manager_close_and_notify_tuntap_fd(m: &mut Manager, ifname: &str) {
    let _ = notify_remove_fd_warn(&fd_name(ifname));
    m.tuntap_fds_by_name.remove(ifname);
}

/// Closes those that no .netdev file wants to keep.
pub fn manager_clear_unmanaged_tuntap_fds(m: &mut Manager) {
    let names: Vec<String> = m.tuntap_fds_by_name.keys().cloned().collect();
    for name in names {
        let keep =
            netdev_get(m, &name).is_some_and(|netdev| netdev.tuntap().is_ok_and(|t| t.keep_fd));
        if !keep {
            manager_close_and_notify_tuntap_fd(m, &name);
        }
    }
}

// SAFETY: it reads and writes the structure.
const TUNSETIFF: PointerRequest<libc::ifreq> = unsafe { PointerRequest::new(libc::TUNSETIFF) };
// SAFETY: as above.
const TUNSETQUEUE: PointerRequest<libc::ifreq> = unsafe { PointerRequest::new(libc::TUNSETQUEUE) };
// SAFETY: it takes a number.
const TUNSETOWNER: NumberRequest = unsafe { NumberRequest::new(libc::TUNSETOWNER) };
// SAFETY: as above.
const TUNSETGROUP: NumberRequest = unsafe { NumberRequest::new(libc::TUNSETGROUP) };
// SAFETY: as above.
const TUNSETPERSIST: NumberRequest = unsafe { NumberRequest::new(libc::TUNSETPERSIST) };

fn ifreq(name: &str, flags: u32) -> libc::ifreq {
    // SAFETY: all zeroes is valid.
    let mut ifr: libc::ifreq = unsafe { std::mem::zeroed() };
    let end = ifr.ifr_name.len() - 1;
    for (to, from) in ifr.ifr_name[..end].iter_mut().zip(name.bytes()) {
        *to = from as libc::c_char;
    }
    ifr.ifr_ifru.ifru_flags = flags as libc::c_short;
    ifr
}

fn netdev_create_tuntap(m: &mut Manager, netdev: &Rc<NetDev>) -> Result {
    let t = netdev.tuntap()?;
    let fd: OwnedFd = OpenOptions::new()
        .read(true)
        .write(true)
        .open(TUN_DEV)
        .map_err(|e| log_link_error_errno!(netdev, errno_of(&e), "Failed to open {TUN_DEV}"))?
        .into();

    let mut flags = if netdev.kind == NetDevKind::Tap {
        IFF_TAP
    } else {
        IFF_TUN
    };
    if !t.packet_info {
        flags |= IFF_NO_PI;
    }
    if t.multi_queue {
        flags |= IFF_MULTI_QUEUE;
    }
    if t.vnet_hdr {
        flags |= IFF_VNET_HDR;
    }
    let mut ifr = ifreq(&netdev.ifname, flags);
    let failed = |name: &str, e| log_link_error_errno!(netdev, e, "{name} failed");
    ioctl_ptr(fd.as_fd(), TUNSETIFF, &mut ifr).map_err(|e| failed("TUNSETIFF", e))?;

    if t.multi_queue {
        // Otherwise the kernel will send packets to our queue, where they are lost because we never read them. That is especially
        // important with KeepCarrier=, which keeps the descriptor. See https://github.com/systemd/systemd/pull/30504.
        let mut detach_request = ifreq("", IFF_DETACH_QUEUE);
        ioctl_ptr(fd.as_fd(), TUNSETQUEUE, &mut detach_request)
            .map_err(|e| failed("TUNSETQUEUE", e))?;
    }
    if let Some(uid) = t.uid {
        ioctl_arg(fd.as_fd(), TUNSETOWNER, uid.into()).map_err(|e| failed("TUNSETOWNER", e))?;
    }
    if let Some(gid) = t.gid {
        ioctl_arg(fd.as_fd(), TUNSETGROUP, gid.into()).map_err(|e| failed("TUNSETGROUP", e))?;
    }
    ioctl_arg(fd.as_fd(), TUNSETPERSIST, 1).map_err(|e| failed("TUNSETPERSIST", e))?;

    netdev_push_tuntap_fd(m, netdev, fd)?;
    netdev_enter_ready(m, netdev);
    Ok(())
}

fn tuntap_drop(m: &mut Manager, netdev: &Rc<NetDev>) {
    manager_close_and_notify_tuntap_fd(m, &netdev.ifname);
}

fn log_system_account_required(ifname: &str, account: &str, kind: &str) {
    log_struct!(
        LOG_WARNING,
        ["MESSAGE_ID" => SD_MESSAGE_SYSTEM_ACCOUNT_REQUIRED, "INTERFACE" => ifname],
        "{account} configured as owner is not a system {kind}. Support for device node ownership by non-system accounts is \
         deprecated and will be removed in the future."
    );
}

fn tuntap_verify(_m: &Manager, netdev: &mut NetDev, filename: &str) -> Result {
    let (kind, ifname) = (netdev.kind, &netdev.ifname);
    for (configured, setting) in [
        (netdev.mtu != 0, "MTUBytes"),
        (netdev.hw_addr.is_some(), "MACAddress"),
    ] {
        if configured {
            log_link_warning!(
                ifname,
                "{setting}= configured for {kind} device in {filename} will be ignored.\n\
                 Please set it in the corresponding .network file."
            );
        }
    }

    let flags = UserDBFlags::SUPPRESS_SHADOW | UserDBFlags::PARSE_NUMERIC;
    let t = netdev.data.tuntap_mut()?;
    if let Some(name) = &t.user_name {
        match userdb_by_name(name, None, flags) {
            Err(e) => {
                log_link_warning_errno_field!(
                    ifname,
                    e,
                    "Cannot resolve user name '{name}', ignoring: {}",
                    strerror_user(e)
                );
            }
            Ok(ur) => {
                if !uid_is_system(ur.uid) {
                    log_system_account_required(ifname, &format!("User '{name}'"), "user");
                }
                t.uid = Some(ur.uid);
            }
        }
    }
    if let Some(name) = &t.group_name {
        match groupdb_by_name(name, None, flags) {
            Err(e) => {
                log_link_warning_errno_field!(
                    ifname,
                    e,
                    "Cannot resolve group name '{name}', ignoring: {}",
                    strerror_group(e)
                );
            }
            Ok(gr) => {
                if !gid_is_system(gr.gid) {
                    log_system_account_required(ifname, &format!("Group '{name}'"), "group");
                }
                t.gid = Some(gr.gid);
            }
        }
    }
    Ok(())
}

const TUNTAP: NetDevVTable = NetDevVTable {
    init: |_| NetDevData::TunTap(TunTap::default()),
    config_verify: Some(tuntap_verify),
    drop: Some(tuntap_drop),
    create: Some(netdev_create_tuntap),
    ..NetDevVTable::DEFAULT
};

pub static TUN_VTABLE: NetDevVTable = NetDevVTable {
    sections: &["Match", "NetDev", "Tun"],
    iftype: ARPHRD_NONE,
    ..TUNTAP
};

pub static TAP_VTABLE: NetDevVTable = NetDevVTable {
    sections: &["Match", "NetDev", "Tap"],
    iftype: ARPHRD_ETHER,
    ..TUNTAP
};
