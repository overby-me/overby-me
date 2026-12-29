//! Creates listening sockets.

use crate::fd_util::AT_FDCWD;
use crate::fs_util::touch;
use crate::mkdir::mkdir_parents_label;
use crate::selinux_util::{
    mac_selinux_bind, mac_selinux_create_socket_clear, mac_selinux_create_socket_prepare,
};
use crate::smack_util::{SmackAttr, mac_smack_apply, mac_smack_apply_fd};
use crate::socket_util::{
    SOMAXCONN_DELUXE, SocketAddress, SocketAddressBindIpv6Only, bind, setsockopt_int, socket,
    socket_address_can_accept, socket_address_family, socket_address_get_path,
    socket_address_verify, socket_bind_to_ifname, socket_ipv6_is_supported, socket_set_freebind,
    socket_set_transparent, socket_setxattr, socket_xattr_supported,
};
use crate::umask_util::UmaskGuard;
use crate::xattr_util::xsetxattr;
use crate::{Errno, Result};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

/// The many parameters of [`socket_address_listen`].
#[derive(Clone, Copy, Debug)]
pub struct SocketListenOptions<'a> {
    /// In addition to the type: `SOCK_CLOEXEC`, `SOCK_NONBLOCK`.
    pub flags: i32,
    pub backlog: i32,
    pub only: SocketAddressBindIpv6Only,
    pub bind_to_device: Option<&'a str>,
    pub reuse_port: bool,
    pub free_bind: bool,
    pub transparent: bool,
    /// For missing parent directories.
    pub directory_mode: libc::mode_t,
    pub socket_mode: libc::mode_t,
    pub selinux_label: Option<&'a str>,
    pub smack_label: Option<&'a str>,
    /// Alternating names and values, for the inode in the file system.
    pub xattr_entrypoint: &'a [String],
    /// The same for the socket itself.
    pub xattr_listen: &'a [String],
}

impl Default for SocketListenOptions<'_> {
    fn default() -> Self {
        Self {
            flags: libc::SOCK_CLOEXEC,
            backlog: SOMAXCONN_DELUXE,
            only: SocketAddressBindIpv6Only::Default,
            bind_to_device: None,
            reuse_port: false,
            free_bind: false,
            transparent: false,
            directory_mode: 0o755,
            socket_mode: 0o666,
            selinux_label: None,
            smack_label: None,
            xattr_entrypoint: &[],
            xattr_listen: &[],
        }
    }
}

/// What to set extended attributes on.
#[derive(Clone, Copy)]
pub enum SocketXattrTarget<'a> {
    Socket(BorrowedFd<'a>),
    Path(&'a str),
}

/// Sets extended attributes, given as alternating names and values. Failures are not fatal.
/// Returns how many were set.
pub fn socket_set_xattrs(target: SocketXattrTarget<'_>, xattrs: &[String]) -> Result<usize> {
    if xattrs.is_empty() || !socket_xattr_supported()? {
        return Ok(0);
    }
    let mut c = 0;
    for [name, value] in xattrs.as_chunks::<2>().0 {
        let r = match target {
            SocketXattrTarget::Socket(fd) => socket_setxattr(fd, name, value),
            SocketXattrTarget::Path(path) => xsetxattr(AT_FDCWD, path, 0, name, value),
        };
        match r {
            Ok(()) => c += 1,
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Failed to set extended attribute '{name}' on socket, ignoring"
                );
            }
        }
    }
    Ok(c)
}

/// Creates a socket, binds it and, if the type has connections, listens on it. A socket that is in
/// the way in the file system is replaced.
pub fn socket_address_listen(a: &SocketAddress, o: &SocketListenOptions<'_>) -> Result<OwnedFd> {
    let family = socket_address_family(a);
    socket_address_verify(a, true)?;
    if family == libc::AF_INET6 && !socket_ipv6_is_supported() {
        return Err(Errno::EAFNOSUPPORT);
    }
    if let Some(label) = o.selinux_label {
        mac_selinux_create_socket_prepare(label)?;
    }
    let owned = socket(family, a.socket_type | o.flags, a.protocol);
    if o.selinux_label.is_some() {
        mac_selinux_create_socket_clear();
    }
    let owned = owned?;
    let fd = owned.as_fd();
    if o.smack_label.is_some()
        && let Err(e) = mac_smack_apply_fd(fd, SmackAttr::Access, o.smack_label)
    {
        log_warning_errno!(e, "Failed to apply SMACK label for socket FD, ignoring");
    }

    if family == libc::AF_INET6 && o.only != SocketAddressBindIpv6Only::Default {
        let only = o.only == SocketAddressBindIpv6Only::Ipv6Only;
        setsockopt_int(fd, libc::IPPROTO_IPV6, libc::IPV6_V6ONLY, only.into())?;
    }
    if matches!(family, libc::AF_INET | libc::AF_INET6) {
        if o.bind_to_device.is_some() {
            socket_bind_to_ifname(fd, o.bind_to_device)?;
        }
        if o.reuse_port
            && let Err(e) = setsockopt_int(fd, libc::SOL_SOCKET, libc::SO_REUSEPORT, 1)
        {
            log_warning_errno!(e, "SO_REUSEPORT failed");
        }
        if o.free_bind
            && let Err(e) = socket_set_freebind(fd, family, true)
        {
            log_warning_errno!(e, "IP_FREEBIND/IPV6_FREEBIND failed");
        }
        if o.transparent
            && let Err(e) = socket_set_transparent(fd, family, true)
        {
            log_warning_errno!(e, "IP_TRANSPARENT/IPV6_TRANSPARENT failed");
        }
    }
    setsockopt_int(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, 1)?;
    let _ = socket_set_xattrs(SocketXattrTarget::Socket(fd), o.xattr_listen);

    let path = socket_address_get_path(a);
    match path {
        Some(p) => {
            let _ = mkdir_parents_label(p, o.directory_mode);
            let umask = UmaskGuard::new(!o.socket_mode & 0o777);
            match mac_selinux_bind(fd, &a.sockaddr) {
                Err(Errno::EADDRINUSE) => {
                    std::fs::remove_file(p).map_err(|_e| Errno::EADDRINUSE)?;
                    mac_selinux_bind(fd, &a.sockaddr)?;
                }
                r => r?,
            }
            drop(umask);
            if o.smack_label.is_some()
                && let Err(e) = mac_smack_apply(p, SmackAttr::Access, o.smack_label)
            {
                log_warning_errno!(e, "Failed to apply SMACK label for socket path, ignoring");
            }
            let _ = socket_set_xattrs(SocketXattrTarget::Path(p), o.xattr_entrypoint);
        }
        None => bind(fd, &a.sockaddr)?,
    }

    if socket_address_can_accept(a) {
        // SAFETY: plain system call.
        Errno::result(unsafe { libc::listen(fd.as_raw_fd(), o.backlog) })?;
    }
    // Whoever watches the inode learns now that connecting works.
    if let Some(p) = path {
        let _ = touch(p);
    }
    Ok(owned)
}

#[cfg(test)]
#[path = "tests/socket_label.rs"]
mod tests;
