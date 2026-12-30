//! Connecting to the bus inside a container (bus-container.c).

use crate::sd_bus::Inner;
use crate::sys;
use sd_basic::env_file::parse_env_file;
use sd_basic::hostname_util::{ValidHostnameFlags, hostname_is_valid};
use sd_basic::namespace_util::*;
use sd_basic::parse_util::parse_pid;
use sd_basic::path_lookup::runtime_directory_generic;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::{Errno, Result, log_debug, log_debug_errno};
use std::os::fd::AsRawFd;
use std::rc::Rc;

pub fn container_get_leader(scope: RuntimeScope, machine: &str) -> Result<libc::pid_t> {
    if machine == ".host" {
        return match scope {
            RuntimeScope::User => Err(Errno::EHOSTDOWN),
            _ => Ok(1),
        };
    }
    if !hostname_is_valid(machine, ValidHostnameFlags::empty()) {
        return Err(Errno::EINVAL);
    }

    let dir = runtime_directory_generic(scope, "systemd/machines")?;
    let [leader, class] = match parse_env_file(&format!("{dir}/{machine}"), ["LEADER", "CLASS"]) {
        Err(Errno::ENOENT) => return Err(Errno::EHOSTDOWN),
        r => r?,
    };
    let leader = leader.ok_or(Errno::ESRCH)?;
    if class.as_deref() != Some("container") {
        return Err(Errno::EMEDIUMTYPE);
    }
    match parse_pid(&leader)? {
        ..=1 => Err(Errno::EBADMSG),
        leader => Ok(leader),
    }
}

impl Inner {
    pub fn container_connect_socket(&mut self) -> Result {
        if self.nspid <= 0 {
            let machine = self.machine.as_deref().ok_or(Errno::EINVAL)?;
            log_debug!(
                "sd-bus: connecting bus{} to machine {machine}...",
                self.spaced_description()
            );
            self.nspid = match container_get_leader(RuntimeScope::User, machine) {
                Err(Errno::EHOSTDOWN | Errno::ENXIO) => {
                    container_get_leader(RuntimeScope::System, machine)?
                }
                r => r?,
            };
        } else {
            log_debug!(
                "sd-bus: connecting bus{} to namespace of PID {}...",
                self.spaced_description(),
                self.nspid
            );
        }

        let which = NamespaceSelection::PIDNS
            | NamespaceSelection::MNTNS
            | NamespaceSelection::USERNS
            | NamespaceSelection::ROOT;
        let ns = namespace_open(self.nspid, which)
            .map_err(|e| log_debug_errno!(e, "Failed to open namespace of PID {}", self.nspid))?;

        let fd = Rc::new(sys::fd_move_above_stdio(self.sockaddr.socket()?));
        self.input_fd = Some(fd.clone());
        self.output_fd = Some(fd.clone());

        let sockaddr = self.sockaddr;
        let connect = || sockaddr.connect(fd.as_raw_fd());
        let ours = are_our_namespaces(ns.borrow()).map_err(|e| {
            log_debug_errno!(
                e,
                "Failed to check if already in PID {} namespaces",
                self.nspid
            )
        })?;
        let r = if ours {
            connect()
        } else {
            let enter_and_connect = || {
                namespace_enter(ns.borrow())?;
                // Only a child of this one is in the pid namespace, and that is what the peer sees.
                // SAFETY: a system call.
                unsafe { sys::run_in_child(c"(sd-buscntr)", connect) }
            };
            // SAFETY: system calls, and what may go to the log before them.
            unsafe { sys::run_in_child(c"(sd-buscntrns)", enter_and_connect) }
        };
        match r {
            Err(Errno::EINPROGRESS) => Ok(()),
            Err(e) => Err(log_debug_errno!(
                e,
                "Failed to connect to D-Bus socket in namespaces of PID {}",
                self.nspid
            )),
            Ok(()) => self.socket_take_fd(),
        }
    }
}
