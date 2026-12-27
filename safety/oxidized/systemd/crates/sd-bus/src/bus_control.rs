//! Talking to the bus driver (bus-control.c): names, matches and credentials.

use crate::bus_creds::*;
use crate::bus_internal::service_name_is_valid;
use crate::bus_match::{MatchRule, MatchScope};
use crate::bus_message::Message;
use crate::bus_protocol::*;
use crate::bus_type::SD_BUS_TYPE_VARIANT;
use crate::codec::{EncodeArgs, UnixFd, Variant};
use crate::error::{BusResult, Error};
use crate::names;
use crate::sd_bus::Bus;
use sd_basic::id128::{Id128, sd_id128_get_machine};
use sd_basic::log::LOG_DEBUG;
use sd_basic::pidref::{PidRef, pidref_set_pidfd};
use sd_basic::time::Usec;
use sd_basic::{Errno, Result, log_debug, log_full_errno_field};
use std::os::fd::AsFd;

/// Takes the name from an owner who said `SD_BUS_NAME_ALLOW_REPLACEMENT`.
pub const SD_BUS_NAME_REPLACE_EXISTING: u64 = 1 << 0;
pub const SD_BUS_NAME_ALLOW_REPLACEMENT: u64 = 1 << 1;
/// Waits in a queue for the name instead of failing.
pub const SD_BUS_NAME_QUEUE: u64 = 1 << 2;

fn driver_method(member: &str) -> Result<Message> {
    Message::new_method_call(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        member,
    )
}

/// What `sd_bus_request_name_async()` does with the reply unless somebody else handles it: gives up
/// the connection if the name is not to be had.
pub fn default_request_name_handler(bus: &Bus, reply: &Message) {
    if let Some(e) = reply.error() {
        let errno = log_full_errno_field!(
            LOG_DEBUG,
            e.errno(),
            "Unable to request name, failing connection: {}",
            e.bus_error_message()
        );
        bus.enter_closing(errno);
        return;
    }
    match reply.read::<u32>() {
        Ok(BUS_NAME_ALREADY_OWNER) => {
            log_debug!("Already owner of requested service name, ignoring.");
        }
        Ok(BUS_NAME_IN_QUEUE) => log_debug!("In queue for requested service name."),
        Ok(BUS_NAME_PRIMARY_OWNER) => log_debug!("Successfully acquired requested service name."),
        Ok(BUS_NAME_EXISTS) => {
            log_debug!("Requested service name already owned, failing connection.");
            bus.enter_closing(Errno::EEXIST);
        }
        Ok(_) => {
            log_debug!("Unexpected response from RequestName(), failing connection.");
            bus.enter_closing(Errno::EPROTO);
        }
        // Not a reply of the bus driver.
        Err(_) => {}
    }
}

/// Whether the reply to RequestName means that the name is ours. False if we are queued for it.
pub fn request_name_result(reply: &Message) -> BusResult<bool> {
    if let Some(e) = reply.error() {
        return Err(e.clone());
    }
    match reply.read::<u32>()? {
        BUS_NAME_PRIMARY_OWNER => Ok(true),
        BUS_NAME_IN_QUEUE => Ok(false),
        BUS_NAME_ALREADY_OWNER => Err(Errno::EALREADY.into()),
        BUS_NAME_EXISTS => Err(Errno::EEXIST.into()),
        _ => Err(Errno::EIO.into()),
    }
}

/// What the reply to an asynchronous ReleaseName means. ESRCH if nobody had the name, EADDRINUSE if
/// somebody else has.
pub fn release_name_result(reply: &Message) -> BusResult {
    let r = read_release_name_result(reply);
    match &r {
        Ok(()) => log_debug!("Name successfully released."),
        Err(e) if reply.error().is_some() => {
            log_debug!("Unable to release name: {}", e.bus_error_message());
        }
        Err(e) if e.errno() == Errno::ESRCH => {
            log_debug!("Name asked to release is not taken currently.");
        }
        Err(e) if e.errno() == Errno::EADDRINUSE => {
            log_debug!("Name asked to release is owned by somebody else.");
        }
        Err(_) => log_debug!("Unexpected response from ReleaseName()."),
    }
    r
}

fn read_release_name_result(reply: &Message) -> BusResult {
    if let Some(e) = reply.error() {
        return Err(e.clone());
    }
    match reply.read::<u32>()? {
        BUS_NAME_RELEASED => Ok(()),
        BUS_NAME_NON_EXISTENT => Err(Errno::ESRCH.into()),
        BUS_NAME_NOT_OWNER => Err(Errno::EADDRINUSE.into()),
        _ => Err(Errno::EIO.into()),
    }
}

impl Bus {
    fn check_bus_client(&self) -> Result {
        if !self.is_bus_client() {
            return Err(Errno::EINVAL);
        }
        if !self.is_open() {
            return Err(Errno::ENOTCONN);
        }
        Ok(())
    }

    fn call_driver<T: EncodeArgs>(&self, member: &str, args: &T) -> BusResult<Message> {
        let mut m = driver_method(member)?;
        m.append_args(args)?;
        self.call(m, 0)
    }

    fn check_own_name(&self, name: &str) -> Result {
        if !service_name_is_valid(name)
            || name.starts_with(':')
            || matches!(name, "org.freedesktop.DBus" | "org.freedesktop.DBus.Local")
        {
            return Err(Errno::EINVAL);
        }
        self.check_bus_client()
    }

    fn request_name_message(&self, name: &str, flags: u64) -> Result<Message> {
        const ALL: u64 =
            SD_BUS_NAME_ALLOW_REPLACEMENT | SD_BUS_NAME_REPLACE_EXISTING | SD_BUS_NAME_QUEUE;
        if flags & !ALL != 0 {
            return Err(Errno::EINVAL);
        }
        self.check_own_name(name)?;

        let mut param = 0;
        if flags & SD_BUS_NAME_ALLOW_REPLACEMENT != 0 {
            param |= BUS_NAME_ALLOW_REPLACEMENT;
        }
        if flags & SD_BUS_NAME_REPLACE_EXISTING != 0 {
            param |= BUS_NAME_REPLACE_EXISTING;
        }
        if flags & SD_BUS_NAME_QUEUE == 0 {
            param |= BUS_NAME_DO_NOT_QUEUE;
        }

        let mut m = driver_method("RequestName")?;
        m.append_args(&(name, param))?;
        Ok(m)
    }

    /// Blocks. True if the name is ours, false if we are queued for it.
    pub fn request_name(&self, name: &str, flags: u64) -> BusResult<bool> {
        let m = self.request_name_message(name, flags)?;
        request_name_result(&self.call(m, 0)?)
    }

    /// Returns the cookie of the reply, see `request_name_result()`.
    pub fn request_name_async(&self, name: &str, flags: u64) -> Result<u64> {
        let m = self.request_name_message(name, flags)?;
        self.send_with_reply(m, 0)
    }

    /// Blocks.
    pub fn release_name(&self, name: &str) -> BusResult {
        self.check_own_name(name)?;
        read_release_name_result(&self.call_driver("ReleaseName", &(name,))?)
    }

    /// Returns the cookie of the reply, see `release_name_result()`.
    pub fn release_name_async(&self, name: &str) -> Result<u64> {
        self.check_own_name(name)?;
        let mut m = driver_method("ReleaseName")?;
        m.append(name)?;
        self.send_with_reply(m, 0)
    }

    fn string_list(&self, member: &str) -> BusResult<Vec<String>> {
        self.check_bus_client()?;
        Ok(self.call_driver(member, &())?.read()?)
    }

    pub fn list_names(&self) -> BusResult<Vec<String>> {
        self.string_list("ListNames")
    }

    pub fn list_activatable_names(&self) -> BusResult<Vec<String>> {
        self.string_list("ListActivatableNames")
    }

    /// Blocks. The error is NameHasNoOwner if nobody has the name.
    pub fn get_name_owner(&self, name: &str) -> BusResult<String> {
        self.check_bus_client()?;
        Ok(self.call_driver("GetNameOwner", &(name,))?.read()?)
    }

    pub fn get_name_owner_async(&self, name: &str) -> Result<u64> {
        self.check_bus_client()?;
        let mut m = driver_method("GetNameOwner")?;
        m.append(name)?;
        self.send_with_reply(m, 0)
    }

    /// Asks for what `name_creds_result()` needs.
    pub fn get_connection_credentials_async(&self, name: &str) -> Result<u64> {
        self.check_bus_client()?;
        let mut m = driver_method("GetConnectionCredentials")?;
        m.append(name)?;
        self.send_with_reply(m, 0)
    }

    /// `sd_bus_get_name_creds()`: blocks. The error has the name of what went wrong if the driver
    /// said so.
    pub fn get_name_creds(&self, name: &str, mask: u64) -> BusResult<Creds> {
        if mask & !SD_BUS_CREDS_AUGMENT > SD_BUS_CREDS_ALL {
            return Err(Errno::EOPNOTSUPP.into());
        }
        if !service_name_is_valid(name) || !self.is_bus_client() {
            return Err(Errno::EINVAL.into());
        }
        let mask = self.local_mask(mask);

        if name == "org.freedesktop.DBus.Local" {
            return Err(Errno::EINVAL.into());
        }
        if name == "org.freedesktop.DBus" {
            return Ok(self.get_owner_creds(mask)?);
        }
        self.check_bus_client()?;

        let mut unique = name.starts_with(':').then(|| name.to_owned());
        if (mask & SD_BUS_CREDS_UNIQUE_NAME != 0 && unique.is_none()) || mask == 0 {
            unique = Some(self.get_name_owner(name)?);
        }
        if mask == 0 {
            return Ok(Creds::default());
        }

        let whom = unique.as_deref().unwrap_or(name);
        let need = Need::new(mask);
        let mut c = Creds::default();
        if need.several() {
            match self.call_driver("GetConnectionCredentials", &(whom,)) {
                Ok(reply) => return name_creds_result(&reply, unique.as_deref(), mask),
                // Fall back to the individual calls.
                Err(e) if e.has_name(names::SD_BUS_ERROR_UNKNOWN_METHOD) => (),
                Err(e) => return Err(e),
            }
        }

        if mask & SD_BUS_CREDS_UNIQUE_NAME != 0 && unique.is_some() {
            c.unique_name = unique.clone();
            c.mask |= SD_BUS_CREDS_UNIQUE_NAME;
        }
        let mut pidref = None;
        if need.pid {
            let u = self
                .call_driver("GetConnectionUnixProcessID", &(whom,))?
                .read::<u32>()? as libc::pid_t;
            pidref = Some(PidRef::from_pid(u));
            if mask & SD_BUS_CREDS_PID != 0 {
                c.pid = u;
                c.mask |= SD_BUS_CREDS_PID;
            }
        }
        if need.uid {
            c.euid = self
                .call_driver("GetConnectionUnixUser", &(whom,))?
                .read()?;
            c.mask |= SD_BUS_CREDS_EUID;
        }
        if need.selinux {
            match self.call_driver("GetConnectionSELinuxSecurityContext", &(whom,)) {
                Ok(reply) => {
                    c.label = Some(label_to_string(&reply.read::<Vec<u8>>()?));
                    c.mask |= SD_BUS_CREDS_SELINUX_CONTEXT;
                }
                Err(e) if e.has_name(names::SD_BUS_ERROR_SELINUX_SECURITY_CONTEXT_UNKNOWN) => (),
                Err(e) => return Err(e),
            }
        }
        if pidref.is_some() {
            ignore_gone(c.add_more(mask, pidref.as_ref()))?;
        }
        Ok(c)
    }

    /// What is in /proc is only about the peer if it runs on the same machine.
    fn local_mask(&self, mask: u64) -> u64 {
        if self.inner().is_local {
            mask
        } else {
            mask & !SD_BUS_CREDS_AUGMENT
        }
    }

    /// `sd_bus_get_owner_creds()`: the credentials of the other end of the socket, a bus or the
    /// client of a private connection. Does not block.
    pub fn get_owner_creds(&self, mask: u64) -> Result<Creds> {
        if mask & !SD_BUS_CREDS_AUGMENT > SD_BUS_CREDS_ALL {
            return Err(Errno::EOPNOTSUPP);
        }
        if !self.is_open() {
            return Err(Errno::ENOTCONN);
        }
        let mask = self.local_mask(mask);
        let peer = self.peer_creds().ok_or(Errno::ENODATA)?;

        let mut c = Creds::default();
        let mut found = false;
        let mut pidref = None;
        if let Some(ucred) = &peer.ucred {
            found = true;
            c.pid = ucred.pid;
            c.mask |= SD_BUS_CREDS_PID & mask;
            pidref = Some(PidRef::from_pid(ucred.pid));
            c.euid = ucred.uid;
            c.egid = ucred.gid;
            if ucred.uid != u32::MAX {
                c.mask |= SD_BUS_CREDS_EUID & mask;
            }
            if ucred.gid != u32::MAX {
                c.mask |= SD_BUS_CREDS_EGID & mask;
            }
        }
        if let Some(label) = &peer.label
            && mask & SD_BUS_CREDS_SELINUX_CONTEXT != 0
        {
            found = true;
            c.label = Some(label.clone());
            c.mask |= SD_BUS_CREDS_SELINUX_CONTEXT;
        }
        if let Some(groups) = &peer.groups
            && mask & SD_BUS_CREDS_SUPPLEMENTARY_GIDS != 0
        {
            found = true;
            c.supplementary_gids = groups.clone();
            c.mask |= SD_BUS_CREDS_SUPPLEMENTARY_GIDS;
        }
        if peer.sockaddr.first() == Some(&0) {
            found = true;
            let text = peer.sockaddr[1..]
                .strip_suffix(b"\0")
                .unwrap_or(&peer.sockaddr[1..]);
            if let Some((comm, description)) = std::str::from_utf8(text)
                .ok()
                .filter(|t| !t.contains('\0'))
                .and_then(parse_sockaddr_string)
            {
                if !comm.is_empty() {
                    c.comm = Some(comm.into());
                    c.mask |= SD_BUS_CREDS_COMM & mask;
                }
                if !description.is_empty() {
                    c.description = Some(description.into());
                    c.mask |= SD_BUS_CREDS_DESCRIPTION & mask;
                }
            }
        }
        if let Some(fd) = &peer.pidfd
            && mask & SD_BUS_CREDS_PIDFD != 0
        {
            found = true;
            c.pidfd = Some(fd.try_clone().map_err(|e| sd_basic::errno::errno_of(&e))?);
            c.mask |= SD_BUS_CREDS_PIDFD;
            pidref = Some(pidref_set_pidfd(fd.as_fd())?);
        }
        if !found {
            return Err(Errno::ENODATA);
        }

        ignore_gone(c.add_more(mask, pidref.as_ref()))?;
        Ok(c)
    }

    fn append_eavesdrop(&self, rule: &str) -> String {
        match (self.is_monitor(), rule) {
            (false, r) => r.into(),
            (true, "") => "eavesdrop='true'".into(),
            (true, r) => format!("{r},eavesdrop='true'"),
        }
    }

    /// `None` if the bus does not have to know about the rule.
    fn match_message(&self, member: &str, rule: &str) -> Result<Option<Message>> {
        if MatchRule::parse(rule)?.scope() == MatchScope::Local || !self.is_bus_client() {
            return Ok(None);
        }
        let mut m = driver_method(member)?;
        m.append(self.append_eavesdrop(rule).as_str())?;
        Ok(Some(m))
    }

    /// Has the bus send us what matches the rule. Blocks until that is in effect. The caller tells
    /// such messages apart with `MatchRule::matches()`.
    pub fn add_match(&self, rule: &str) -> BusResult {
        match self.match_message("AddMatch", rule)? {
            Some(m) => self.call(m, 0).map(drop),
            None => Ok(()),
        }
    }

    /// Returns the cookie of the reply, `None` if there will be none because the bus is not involved.
    /// Upstream gives up the connection if that reply is an error.
    pub fn add_match_async(&self, rule: &str) -> Result<Option<u64>> {
        self.add_match_async_full(rule, 0)
    }

    pub fn add_match_async_full(&self, rule: &str, usec: Usec) -> Result<Option<u64>> {
        self.match_message("AddMatch", rule)?
            .map(|m| self.send_with_reply(m, usec))
            .transpose()
    }

    /// Does not wait for the result.
    pub fn remove_match(&self, rule: &str) -> Result {
        if let Some(m) = self.match_message("RemoveMatch", rule)? {
            self.send(m)?;
        }
        Ok(())
    }

    /// Has the bus send us everything that matches one of the rules, no matter whom it is for, and
    /// nothing else from now on. No rule at all means everything.
    pub fn become_monitor(&self, rules: &[String]) -> BusResult {
        let mut m = Message::new_method_call(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus.Monitoring"),
            "BecomeMonitor",
        )?;
        m.append_args(&(rules, 0u32))?;
        self.call(m, 0).map(drop)
    }

    /// `sd_bus_get_name_machine_id()`
    pub fn get_name_machine_id(&self, name: &str) -> BusResult<Id128> {
        if !service_name_is_valid(name) {
            return Err(Errno::EINVAL.into());
        }
        self.check_bus_client()?;
        if self.unique_name().as_deref() == Some(name) {
            return Ok(sd_id128_get_machine()?);
        }

        let mut m = Message::new_method_call(
            Some(name),
            "/",
            Some("org.freedesktop.DBus.Peer"),
            "GetMachineId",
        )?;
        m.set_auto_start(false)?;
        Ok(self.call(m, 0)?.read::<&str>()?.parse()?)
    }
}

/// The process may be gone by the time we look at it. What the bus said is still true.
fn ignore_gone(r: Result) -> Result {
    match r {
        Err(Errno::ESRCH) => Ok(()),
        r => r,
    }
}

fn label_to_string(b: &[u8]) -> String {
    let b = b.split(|c| *c == 0).next().unwrap_or(&[]);
    String::from_utf8_lossy(b).into_owned()
}

/// Program and connection name out of `RANDOM/bus/COMM/DESCRIPTION`, see `bind_description()`.
fn parse_sockaddr_string(t: &str) -> Option<(&str, &str)> {
    t.split_once("/bus/")?.1.split_once('/')
}

struct Need {
    pid: bool,
    pidfd: bool,
    uid: bool,
    gids: bool,
    selinux: bool,
}

impl Need {
    fn new(mask: u64) -> Self {
        const FROM_PROC: u64 = SD_BUS_CREDS_UID
            | SD_BUS_CREDS_SUID
            | SD_BUS_CREDS_FSUID
            | SD_BUS_CREDS_GID
            | SD_BUS_CREDS_EGID
            | SD_BUS_CREDS_SGID
            | SD_BUS_CREDS_FSGID
            | SD_BUS_CREDS_SUPPLEMENTARY_GIDS
            | SD_BUS_CREDS_COMM
            | SD_BUS_CREDS_EXE
            | SD_BUS_CREDS_CMDLINE
            | SD_BUS_CREDS_CGROUP
            | SD_BUS_CREDS_UNIT
            | SD_BUS_CREDS_USER_UNIT
            | SD_BUS_CREDS_SLICE
            | SD_BUS_CREDS_SESSION
            | SD_BUS_CREDS_OWNER_UID
            | SD_BUS_CREDS_EFFECTIVE_CAPS
            | SD_BUS_CREDS_PERMITTED_CAPS
            | SD_BUS_CREDS_INHERITABLE_CAPS
            | SD_BUS_CREDS_BOUNDING_CAPS
            | SD_BUS_CREDS_SELINUX_CONTEXT
            | SD_BUS_CREDS_AUDIT_SESSION_ID
            | SD_BUS_CREDS_AUDIT_LOGIN_UID
            | SD_BUS_CREDS_PIDFD;
        let augment = mask & SD_BUS_CREDS_AUGMENT != 0 && mask & FROM_PROC != 0;
        Self {
            pid: mask & SD_BUS_CREDS_PID != 0 || augment,
            pidfd: mask & SD_BUS_CREDS_PIDFD != 0 || augment,
            uid: mask & SD_BUS_CREDS_EUID != 0,
            gids: mask & SD_BUS_CREDS_SUPPLEMENTARY_GIDS != 0,
            selinux: mask & SD_BUS_CREDS_SELINUX_CONTEXT != 0,
        }
    }

    fn several(&self) -> bool {
        [self.pid, self.pidfd, self.uid, self.gids, self.selinux]
            .iter()
            .filter(|b| **b)
            .count()
            > 1
    }
}

/// The credentials in a reply to GetConnectionCredentials, and what /proc adds if `mask` allows.
pub fn name_creds_result(reply: &Message, unique: Option<&str>, mask: u64) -> BusResult<Creds> {
    if let Some(e) = reply.error() {
        return Err(e.clone());
    }

    let need = Need::new(mask);
    let mut c = Creds::default();
    if mask & SD_BUS_CREDS_UNIQUE_NAME != 0
        && let Some(unique) = unique
    {
        c.unique_name = Some(unique.into());
        c.mask |= SD_BUS_CREDS_UNIQUE_NAME;
    }

    let mut pidref: Option<PidRef> = None;
    reply.enter_container(b'a', Some("{sv}"))?;
    while reply.enter_container(b'e', Some("sv"))? {
        match reply.read::<&str>()? {
            "UnixUserID" if need.uid => {
                c.euid = reply.read::<Variant<u32>>()?.0;
                c.mask |= SD_BUS_CREDS_EUID;
            }
            "ProcessID" if need.pid => {
                let p = reply.read::<Variant<u32>>()?.0 as libc::pid_t;
                pidref.get_or_insert_with(|| PidRef::from_pid(p));
                if mask & SD_BUS_CREDS_PID != 0 {
                    c.pid = p;
                    c.mask |= SD_BUS_CREDS_PID;
                }
            }
            "LinuxSecurityLabel" if need.selinux => {
                c.label = Some(label_to_string(reply.read::<Variant<&[u8]>>()?.0));
                c.mask |= SD_BUS_CREDS_SELINUX_CONTEXT;
            }
            "ProcessFD" if need.pidfd => {
                let UnixFd(fd) = reply.read::<Variant<UnixFd>>()?.0;
                pidref = Some(pidref_set_pidfd(fd.as_fd())?);
                if mask & SD_BUS_CREDS_PIDFD != 0 {
                    c.pidfd = Some(fd);
                    c.mask |= SD_BUS_CREDS_PIDFD;
                }
            }
            // The primary group is in there as well, but there is no telling which one it is.
            "UnixGroupIDs" if need.gids => {
                c.supplementary_gids = reply.read::<Variant<Vec<u32>>>()?.0;
                c.mask |= SD_BUS_CREDS_SUPPLEMENTARY_GIDS;
            }
            _ => {
                reply.skip(Some(&(SD_BUS_TYPE_VARIANT as char).to_string()))?;
            }
        }
        reply.exit_container()?;
    }
    reply.exit_container()?;

    if need.pid && pidref.is_none() {
        return Err(Error::from(Errno::EPROTO));
    }

    if pidref.is_some() {
        ignore_gone(c.add_more(mask, pidref.as_ref()))?;
    }
    Ok(c)
}
