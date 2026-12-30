//! `src/shared/userdb.c`: asks the local services, NSS and the drop-in files about users and groups.
//!
//! All of this blocks. Errors that mean something:
//!
//! - `ESRCH`: no such user or group, or the end of an iteration
//! - `ENOEXEC`: there is one, but it does not match
//! - `ENOLINK`: Varlink is turned off, and there is no other source
//! - `EOPNOTSUPP`: the service cannot enumerate
//! - `EHOSTDOWN`: a service failed
//! - `ETIMEDOUT`

use std::collections::VecDeque;
use std::fs::File;
use std::os::fd::{AsFd, BorrowedFd};

use libc::{gid_t, uid_t};
use sd_basic::conf_files::{ConfFilesFlags, conf_files_list_strv};
use sd_basic::errno::{errno_is_not_supported, errno_is_privilege, errno_of};
use sd_basic::io_util::ppoll_usec;
use sd_basic::parse_util::parse_boolean;
use sd_basic::path_util::{hidden_or_backup_file, path_extract_filename};
use sd_basic::socket_util::socket_xattr_supported;
use sd_basic::strv::strv_fnmatch_full;
use sd_basic::time::USEC_INFINITY;
use sd_basic::uid_classification::{
    FOREIGN_UID_BASE, gid_is_foreign, gid_is_system, uid_is_foreign, uid_is_system,
};
use sd_basic::user_util::{
    GID_INVALID, GID_NOBODY, NOBODY_GROUP_NAME, NOBODY_USER_NAME, NOLOGIN, UID_INVALID, UID_NOBODY,
    ValidUserFlags, gid_is_valid, parse_gid, parse_uid, parse_uid_range, synthesize_nobody,
    uid_is_valid, valid_user_group_name,
};
use sd_basic::xattr_util::{getxattr_at_malloc, getxattr_at_strv};
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_debug_errno_field};
use sd_varlink::json::{self, Builder, DispatchField, DispatchFlags, Value, VariantType};
use sd_varlink::{ERROR_TIMEOUT, Reply, Step, Varlink, dispatch_table, error_is_invalid_parameter};

use crate::group_record::GroupRecord;
use crate::user_record::{
    USER_DISPOSITION_MASK_ALL, UserDBMatch, UserDisposition, UserRecord, UserRecordLoadFlags as L,
    disposition_bit,
};
use crate::user_record_nss::{
    GroupIterator, PasswdIterator, nss_group_record_by_gid, nss_group_record_by_name,
    nss_group_to_group_record, nss_passwd_to_user_record, nss_sgrp_for_group, nss_spwd_for_passwd,
    nss_user_record_by_name, nss_user_record_by_uid,
};
use crate::userdb_dropin::{
    USERDB_DROPIN_DIRS, dropin_group_record_by_gid, dropin_group_record_by_name,
    dropin_user_record_by_name, dropin_user_record_by_uid,
};

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct UserDBFlags: u32 {
        /// No NSS, neither here nor by asking a service.
        const EXCLUDE_NSS = 1 << 0;
        const EXCLUDE_VARLINK = 1 << 1;
        const EXCLUDE_DROPIN = 1 << 2;

        /// Do not read shadow entries here. A service might do that anyway.
        const SUPPRESS_SHADOW = 1 << 3;
        const EXCLUDE_DYNAMIC_USER = 1 << 4;
        const AVOID_MULTIPLEXER = 1 << 5;
        /// Do not make up root and nobody if nobody knows them.
        const DONT_SYNTHESIZE_INTRINSIC = 1 << 6;
        const DONT_SYNTHESIZE_FOREIGN = 1 << 7;

        const NSS_ONLY = Self::EXCLUDE_VARLINK.bits()
            | Self::EXCLUDE_DROPIN.bits()
            | Self::DONT_SYNTHESIZE_INTRINSIC.bits()
            | Self::DONT_SYNTHESIZE_FOREIGN.bits();
        const DROPIN_ONLY = Self::EXCLUDE_NSS.bits()
            | Self::EXCLUDE_VARLINK.bits()
            | Self::DONT_SYNTHESIZE_INTRINSIC.bits()
            | Self::DONT_SYNTHESIZE_FOREIGN.bits();

        /// A name that is a number is an ID.
        const PARSE_NUMERIC = 1 << 8;
        /// Make up system users and groups that do not exist.
        const SYNTHESIZE_NUMERIC = 1 << 9;
        /// Ask each service, and not the multiplexer. That one does not know our `$SYSTEMD_BYPASS_USERDB`, and would ask us while we wait for it.
        /// Only for programs that nss-systemd is linked into.
        const DIRECTLY = 1 << 10;
    }
}

impl UserDBFlags {
    /// systemd-userdbd may answer for all services at once, if nothing is wanted that it does not know of.
    #[must_use]
    pub const fn asks_multiplexer(self) -> bool {
        !self.intersects(
            Self::AVOID_MULTIPLEXER
                .union(Self::DIRECTLY)
                .union(Self::EXCLUDE_DYNAMIC_USER)
                .union(Self::EXCLUDE_NSS)
                .union(Self::EXCLUDE_DROPIN)
                .union(Self::DONT_SYNTHESIZE_INTRINSIC)
                .union(Self::DONT_SYNTHESIZE_FOREIGN),
        )
    }
}

const SOCKET_DIR: &str = "/run/systemd/userdb/";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LookupWhat {
    User,
    Group,
    Membership,
}

/// Which services to ask, as they can say in extended attributes of their sockets that they never
/// know anything outside of some range or pattern.
#[derive(Default)]
struct SocketFilter<'a> {
    uid: Option<uid_t>,
    gid: Option<gid_t>,
    username: Option<&'a str>,
    groupname: Option<&'a str>,
}

enum Found {
    User(Box<UserRecord>),
    Group(Box<GroupRecord>),
    Membership(String, String),
}

/// What NSS is asked while iterating.
enum NssIterator {
    Passwd(PasswdIterator),
    Group(GroupIterator),
}

/// The members of a group that are left.
struct MembersOfGroup {
    group: String,
    members: VecDeque<String>,
}

/// A query that is going on, with all the services it was sent to.
pub struct UserDBIterator {
    what: LookupWhat,
    flags: UserDBFlags,
    /// The socket path is the description of each.
    links: VecDeque<Varlink>,
    method: &'static str,
    query: Value,
    more: bool,
    nss_covered: bool,
    nss_iterating: Option<NssIterator>,
    dropin_covered: bool,
    synthesize_root: bool,
    synthesize_nobody: bool,
    nss_systemd_blocked: bool,
    dropins: VecDeque<String>,
    error: Option<Errno>,
    n_found: usize,
    found: Option<Found>,
    members_of_group: Option<MembersOfGroup>,
    filter_user_name: Option<String>,
    filter_group_name: Option<String>,
}

impl Drop for UserDBIterator {
    fn drop(&mut self) {
        self.nss_iterating = None;
        if self.nss_systemd_blocked {
            let _ = userdb_block_nss_systemd(false);
        }
    }
}

struct UserGroupData {
    record: Value,
    incomplete: bool,
}

const USER_GROUP_DATA: &[DispatchField<UserGroupData>] = dispatch_table! { UserGroupData;
    "record", _, json::dispatch_variant, record, 0;
    "incomplete", VariantType::Boolean, json::dispatch_bool, incomplete, 0;
};

#[derive(Default)]
struct MembershipData {
    user_name: Option<String>,
    group_name: Option<String>,
}

const MEMBERSHIP_DATA: &[DispatchField<MembershipData>] = dispatch_table! { MembershipData;
    "userName", VariantType::String, json::dispatch_user_group_name, user_name, json::RELAX;
    "groupName", VariantType::String, json::dispatch_user_group_name, group_name, json::RELAX;
};

/// Services older than 258 do not have these. Then we ask without them, since we filter here as
/// well.
const OPTIONAL_FIELDS: &[&str] = &[
    "fuzzyNames",
    "dispositionMask",
    "uuid",
    "uidMin",
    "uidMax",
    "gidMin",
    "gidMax",
];

fn user_group_data(parameters: &Value) -> Result<UserGroupData> {
    let mut data = UserGroupData {
        record: Value::NULL,
        incomplete: false,
    };
    json::dispatch(
        parameters,
        USER_GROUP_DATA,
        DispatchFlags::ALLOW_EXTENSIONS,
        &mut data,
    )?;
    if data.record.is_null() {
        log_debug!("Reply is missing record key");
        return Err(Errno::EIO);
    }
    Ok(data)
}

/// The errno for an error of a service. Names it calls invalid are those of users that cannot exist.
fn lookup_error(error_id: &str, parameters: &Value) -> Errno {
    match error_id {
        "io.systemd.UserDatabase.NoRecordFound"
        | "io.systemd.UserDatabase.ConflictingRecordFound" => Errno::ESRCH,
        _ if error_is_invalid_parameter(Some(error_id), parameters, Some("userName"))
            || error_is_invalid_parameter(Some(error_id), parameters, Some("groupName")) =>
        {
            Errno::ESRCH
        }
        "io.systemd.UserDatabase.NonMatchingRecordFound" => Errno::ENOEXEC,
        "io.systemd.UserDatabase.ServiceNotAvailable" => Errno::EHOSTDOWN,
        "io.systemd.UserDatabase.EnumerationNotSupported" => Errno::EOPNOTSUPP,
        ERROR_TIMEOUT => Errno::ETIMEDOUT,
        _ => Errno::EIO,
    }
}

impl UserDBIterator {
    fn new(what: LookupWhat, flags: UserDBFlags) -> Self {
        let intrinsic = !flags.contains(UserDBFlags::DONT_SYNTHESIZE_INTRINSIC);
        Self {
            what,
            flags,
            links: VecDeque::new(),
            method: "",
            query: Value::NULL,
            more: false,
            nss_covered: false,
            nss_iterating: None,
            dropin_covered: false,
            synthesize_root: intrinsic,
            synthesize_nobody: intrinsic,
            nss_systemd_blocked: false,
            dropins: VecDeque::new(),
            error: None,
            n_found: 0,
            found: None,
            members_of_group: None,
            filter_user_name: None,
            filter_group_name: None,
        }
    }

    /// Keeps NSS from asking us in turn.
    fn block_nss_systemd(&mut self) -> Result {
        if !self.nss_systemd_blocked {
            userdb_block_nss_systemd(true)?;
            self.nss_systemd_blocked = true;
        }
        Ok(())
    }

    /// Asks again without the optional fields if one of them is what the service complains about.
    fn maybe_restart_query(
        &mut self,
        path: &str,
        parameters: &Value,
        error_id: &str,
    ) -> Result<bool> {
        let restart = OPTIONAL_FIELDS.iter().any(|f| {
            error_is_invalid_parameter(Some(error_id), parameters, Some(f))
                && self.query.get(f).is_some()
        });
        if !restart {
            return Ok(false);
        }
        let mut patched_query = self.query.clone();
        json::filter(&mut patched_query, OPTIONAL_FIELDS)?;
        self.connect(path, &patched_query)?;
        log_debug!("Restarted query to service '{path}' due to missing features.");
        Ok(true)
    }

    fn on_record(&mut self, parameters: &Value) -> Result {
        let load_flags = L::LOAD_REFUSE_SECRET | L::PERMISSIVE;
        match self.what {
            LookupWhat::User => {
                let data = user_group_data(parameters)?;
                let mut hr = UserRecord::load(&data.record, load_flags)?;
                if hr.service.is_none() {
                    log_debug!("User record does not carry service information, refusing.");
                    return Err(Errno::EINVAL);
                }
                hr.incomplete = data.incomplete;
                self.saw_user(hr.user_name.as_deref(), hr.uid);
                self.found = Some(Found::User(Box::new(hr)));
            }
            LookupWhat::Group => {
                let data = user_group_data(parameters)?;
                let mut g = GroupRecord::load(&data.record, load_flags)?;
                if g.service.is_none() {
                    log_debug!("Group record does not carry service information, refusing.");
                    return Err(Errno::EINVAL);
                }
                g.incomplete = data.incomplete;
                self.saw_group(g.group_name.as_deref(), g.gid);
                self.found = Some(Found::Group(Box::new(g)));
            }
            LookupWhat::Membership => {
                let mut data = MembershipData::default();
                json::dispatch(
                    parameters,
                    MEMBERSHIP_DATA,
                    DispatchFlags::ALLOW_EXTENSIONS,
                    &mut data,
                )?;
                if let (Some(user), Some(group)) = (data.user_name, data.group_name) {
                    self.found = Some(Found::Membership(user, group));
                }
            }
        }
        self.n_found += 1;
        Ok(())
    }

    /// The name is what identifies root. That of nobody differs between systems, the UID does not.
    fn saw_user(&mut self, name: Option<&str>, uid: uid_t) {
        self.synthesize_root &= name != Some("root");
        self.synthesize_nobody &= uid != UID_NOBODY;
    }

    fn saw_group(&mut self, name: Option<&str>, gid: gid_t) {
        self.synthesize_root &= name != Some("root");
        self.synthesize_nobody &= gid != GID_NOBODY;
    }

    /// Takes a reply, and drops the link unless there is more to come.
    fn on_query_reply(&mut self, link: Varlink, reply: &Reply) {
        let r = if let Some(error_id) = &reply.error_id {
            log_debug!("Got lookup error: {error_id}");
            match self.maybe_restart_query(link.description(), &reply.parameters, error_id) {
                Ok(true) => Ok(()),
                Ok(false) => Err(lookup_error(error_id, &reply.parameters)),
                Err(e) => Err(e),
            }
        } else {
            match self.on_record(&reply.parameters) {
                Ok(()) if reply.continues() => {
                    self.links.push_back(link);
                    return;
                }
                r => r,
            }
        };

        // ENOEXEC wins over ESRCH, and that over all others: bad errors do not matter as long as at
        // least one service ended cleanly.
        match r {
            Err(e @ Errno::ENOEXEC) => self.error = Some(e),
            Err(e @ Errno::ESRCH) if self.error != Some(Errno::ENOEXEC) => self.error = Some(e),
            Err(e) if self.error.is_none() => self.error = Some(e),
            _ => {}
        }
    }

    fn connect(&mut self, path: &str, query: &Value) -> Result {
        let mut vl = Varlink::connect_address(path).inspect_err(|e| {
            log_debug_errno!(*e, "Unable to connect to {path}");
        })?;
        vl.set_description(path);

        let service = path_extract_filename(path).inspect_err(|e| {
            log_debug_errno!(*e, "Failed to extract service name from socket path");
        })?;
        let mut patched_query = query.clone();
        json::set_field(&mut patched_query, "service", Value::from(service)).inspect_err(|e| {
            log_debug_errno!(*e, "Unable to set service JSON field");
        })?;

        if self.more {
            vl.observe(self.method, patched_query)
        } else {
            vl.invoke(self.method, patched_query)
        }
        .inspect_err(|e| {
            log_debug_errno!(*e, "Failed to invoke varlink method");
        })?;
        self.links.push_back(vl);
        Ok(())
    }

    fn start_query(
        &mut self,
        method: &'static str,
        more: bool,
        query: &Value,
        sfilter: Option<&SocketFilter<'_>>,
    ) -> Result {
        use UserDBFlags as F;

        let flags = self.flags;
        if flags.contains(F::EXCLUDE_VARLINK) {
            return Err(Errno::ENOLINK);
        }
        self.method = method;
        self.query = query.clone();
        self.more = more;

        let list = |e: &str| {
            e.split(':')
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let except = match std::env::var("SYSTEMD_BYPASS_USERDB") {
            Ok(e) => match parse_boolean(&e) {
                Ok(true) => return Err(Errno::ENOLINK),
                Ok(false) => Vec::new(),
                Err(_) => list(&e),
            },
            Err(_) => Vec::new(),
        };
        let only = std::env::var("SYSTEMD_ONLY_USERDB").ok().map(|e| list(&e));
        let wanted = |name: &str| {
            !except.iter().any(|e| e == name)
                && only
                    .as_ref()
                    .is_none_or(|only| only.iter().any(|o| o == name))
        };

        const MULTIPLEXER: &str = "io.systemd.Multiplexer";
        if flags.asks_multiplexer()
            && wanted(MULTIPLEXER)
            && self
                .connect(&format!("{SOCKET_DIR}{MULTIPLEXER}"), query)
                .is_ok()
        {
            self.nss_covered = true;
            self.dropin_covered = true;
            return Ok(());
        }

        let directory = |e: std::io::Error| match errno_of(&e) {
            Errno::ENOENT => Errno::ESRCH,
            e => e,
        };
        let dir_fd = File::open(SOCKET_DIR).map_err(directory)?;
        let mut ret = Ok(());
        for de in std::fs::read_dir(SOCKET_DIR).map_err(directory)? {
            let de = de.map_err(|e| errno_of(&e))?;
            let Ok(name) = de.file_name().into_string() else {
                continue;
            };
            if hidden_or_backup_file(&name) || name == MULTIPLEXER || !wanted(&name) {
                continue;
            }
            if flags.contains(F::EXCLUDE_DYNAMIC_USER) && name == "io.systemd.DynamicUser" {
                continue;
            }
            // Without the multiplexer we do NSS and the files ourselves. Within userdbd asking the
            // services for that would be asking ourselves.
            let is_nss = name == "io.systemd.NameServiceSwitch";
            if is_nss && flags.intersects(F::EXCLUDE_NSS | F::AVOID_MULTIPLEXER) {
                continue;
            }
            let is_dropin = name == "io.systemd.DropIn";
            if is_dropin && flags.intersects(F::EXCLUDE_DROPIN | F::AVOID_MULTIPLEXER) {
                continue;
            }

            let p = format!("{SOCKET_DIR}{name}");
            if !socket_filter_test(sfilter, dir_fd.as_fd(), &name, &p) {
                continue;
            }
            let r = self.connect(&p, query);
            self.nss_covered |= is_nss && r.is_ok();
            self.dropin_covered |= is_dropin && r.is_ok();
            ret = ret.and(r);
        }

        if self.links.is_empty() {
            return Err(ret.err().unwrap_or(Errno::ESRCH));
        }
        Ok(())
    }

    /// Does one thing that is to be done, and waits if there is nothing.
    fn run(&mut self) -> Result {
        for _ in 0..self.links.len() {
            let Some(mut link) = self.links.pop_front() else {
                break;
            };
            match link.process() {
                Ok(Step::Idle) => self.links.push_back(link),
                Ok(Step::Reply(reply)) => {
                    self.on_query_reply(link, &reply);
                    return Ok(());
                }
                Ok(Step::Progress) => {
                    self.links.push_back(link);
                    return Ok(());
                }
                // It is over, and there was no reply.
                Err(Errno::ENOTCONN) => {
                    self.error.get_or_insert(Errno::EIO);
                    return Ok(());
                }
                // The next step has this as a reply.
                Err(_) => {
                    self.links.push_back(link);
                    return Ok(());
                }
            }
        }

        let mut fds = Vec::with_capacity(self.links.len());
        let mut timeout = USEC_INFINITY;
        for link in &self.links {
            fds.push(libc::pollfd {
                fd: link.fd()?,
                events: link.events()?,
                revents: 0,
            });
            let deadline = link.timeout()?;
            if deadline != USEC_INFINITY {
                timeout = timeout
                    .min(deadline.saturating_sub(sd_basic::time::now(libc::CLOCK_MONOTONIC)));
            }
        }
        match ppoll_usec(&mut fds, timeout) {
            Ok(_) => {}
            Err(Errno::EINTR) => return Ok(()),
            Err(e) => return Err(e),
        }
        for (link, fd) in self.links.iter_mut().zip(&fds) {
            link.handle_revents(fd.revents);
        }
        Ok(())
    }

    /// The next answer of the services.
    fn process(&mut self) -> Result<Found> {
        loop {
            if let Some(found) = self.found.take() {
                return Ok(found);
            }
            if self.links.is_empty() {
                return Err(self.error.unwrap_or(Errno::ESRCH));
            }
            self.run()?;
        }
    }

    fn process_user(&mut self) -> Result<UserRecord> {
        match self.process()? {
            Found::User(u) => Ok(*u),
            _ => Err(Errno::EIO),
        }
    }

    fn process_group(&mut self) -> Result<GroupRecord> {
        match self.process()? {
            Found::Group(g) => Ok(*g),
            _ => Err(Errno::EIO),
        }
    }

    fn use_nss(&self, covered: bool) -> bool {
        !self.flags.contains(UserDBFlags::EXCLUDE_NSS) && !covered
    }

    fn use_dropin(&self, covered: bool) -> bool {
        !self.flags.contains(UserDBFlags::EXCLUDE_DROPIN) && !covered
    }

    fn find_dropins(&mut self, what: &str, flags: ConfFilesFlags) {
        match conf_files_list_strv(
            Some(&format!(".{what}")),
            None,
            ConfFilesFlags::REGULAR | flags,
            &USERDB_DROPIN_DIRS,
        ) {
            Ok(l) => self.dropins = l.into(),
            Err(e) => {
                log_debug_errno!(e, "Failed to find {what} drop-ins, ignoring");
            }
        }
    }

    /// The next drop-in file named by an ID, that and its path.
    fn next_dropin(
        &mut self,
        suffix: &str,
        parse: fn(&str) -> Result<u32>,
    ) -> Result<Option<(u32, String)>> {
        while let Some(i) = self.dropins.pop_front() {
            let filename = path_extract_filename(&i)?;
            if let Some(id) = filename.strip_suffix(suffix).and_then(|n| parse(n).ok()) {
                return Ok(Some((id, i)));
            }
        }
        Ok(None)
    }
}

/// Matches the ranges in an attribute like "1000,2000-2999". Whatever is unclear matches.
fn socket_filter_id_test(
    id: Option<u32>,
    xattr: &str,
    dir_fd: BorrowedFd,
    fname: &str,
    full_path: &str,
) -> bool {
    let Some(id) = id else { return true };
    let t = match getxattr_at_malloc(dir_fd, fname, xattr, libc::AT_SYMLINK_FOLLOW) {
        Ok(t) => t,
        Err(e) => return socket_filter_no_xattr(e, xattr, full_path),
    };
    for i in String::from_utf8_lossy(&t)
        .trim_end_matches('\0')
        .split(',')
        .filter(|i| !i.is_empty())
    {
        match parse_uid_range(i) {
            Ok((x, y)) if (x..=y).contains(&id) => return true,
            Ok(_) => {}
            Err(e) => {
                log_debug_errno_field!(
                    e,
                    "Malformed extended attribute '{xattr}' on '{full_path}', ignoring."
                );
                return true;
            }
        }
    }
    false
}

fn socket_filter_no_xattr(e: Errno, xattr: &str, full_path: &str) -> bool {
    if errno_is_not_supported(e) {
        log_debug_errno!(
            e,
            "Extended attributes on sockets not supported after all, ignoring"
        );
    } else if e != Errno::ENODATA {
        log_debug_errno!(
            e,
            "Unexpected error while reading extended attribute '{xattr}' of '{full_path}', ignoring"
        );
    }
    true
}

/// Matches an attribute that is a list of patterns, separated by NUL bytes.
fn socket_filter_name_test(
    name: Option<&str>,
    xattr: &str,
    dir_fd: BorrowedFd,
    fname: &str,
    full_path: &str,
) -> bool {
    let Some(name) = name else { return true };
    match getxattr_at_strv(dir_fd, fname, xattr, libc::AT_SYMLINK_FOLLOW) {
        Ok(l) => strv_fnmatch_full(&l, name, libc::FNM_NOESCAPE).is_some(),
        Err(e) => socket_filter_no_xattr(e, xattr, full_path),
    }
}

fn socket_filter_test(
    sfilter: Option<&SocketFilter<'_>>,
    dir_fd: BorrowedFd,
    fname: &str,
    full_path: &str,
) -> bool {
    let Some(f) = sfilter else { return true };
    if socket_xattr_supported() == Ok(false) {
        return true;
    }
    socket_filter_id_test(f.uid, "user.userdb.uid", dir_fd, fname, full_path)
        && socket_filter_id_test(f.gid, "user.userdb.gid", dir_fd, fname, full_path)
        && socket_filter_name_test(f.username, "user.userdb.username", dir_fd, fname, full_path)
        && socket_filter_name_test(
            f.groupname,
            "user.userdb.groupname",
            dir_fd,
            fname,
            full_path,
        )
}

fn synthetic_root_user_build() -> Result<UserRecord> {
    UserRecord::build(
        Builder::new()
            .string("userName", "root")
            .unsigned("uid", 0u32)
            .unsigned("gid", 0u32)
            .string("homeDirectory", "/root")
            .string("disposition", "intrinsic"),
    )
}

fn synthetic_nobody_user_build() -> Result<UserRecord> {
    UserRecord::build(
        Builder::new()
            .string("userName", NOBODY_USER_NAME)
            .unsigned("uid", UID_NOBODY)
            .unsigned("gid", GID_NOBODY)
            .string("shell", NOLOGIN)
            .boolean("locked", true)
            .string("disposition", "intrinsic"),
    )
}

fn synthetic_foreign_user_build(foreign_uid: uid_t) -> Result<UserRecord> {
    // The last one of the range is the 16-bit -1, which is no valid UID in the image.
    if !uid_is_valid(foreign_uid) || foreign_uid > 0xFFFF {
        return Err(Errno::ESRCH);
    }
    UserRecord::build(
        Builder::new()
            .string("userName", format!("foreign-{foreign_uid}").as_str())
            .string(
                "realName",
                format!("Foreign System Image UID {foreign_uid}").as_str(),
            )
            .unsigned("uid", FOREIGN_UID_BASE + foreign_uid)
            .unsigned("gid", FOREIGN_UID_BASE + foreign_uid)
            .string("shell", NOLOGIN)
            .boolean("locked", true)
            .string("disposition", "foreign"),
    )
}

fn synthetic_numeric_user_build(uid: uid_t) -> Result<UserRecord> {
    if uid == 0 || !uid_is_system(uid) {
        return Err(Errno::ESRCH);
    }
    UserRecord::build(
        Builder::new()
            .string("userName", format!("unknown-{uid}").as_str())
            .string("realName", format!("Unknown System UID {uid}").as_str())
            .unsigned("uid", uid)
            .string("disposition", "system"),
    )
}

/// The UID within the foreign range of a name like "foreign-NNN". GIDs are the same.
fn user_name_foreign_extract_uid(name: &str) -> Option<uid_t> {
    name.strip_prefix("foreign-")
        .and_then(|e| parse_uid(e).ok())
        .filter(|uid| *uid <= 0xFFFF)
}

/// `query` with what to match, where `min` and `max` are the names of the fields for the IDs.
fn query_append_match(
    mut query: Value,
    m: Option<&UserDBMatch>,
    min: &str,
    max: &str,
) -> Result<Value> {
    let Some(m) = m.filter(|m| m.is_set()) else {
        return Ok(query);
    };

    // Upstream has the mask in there only when it is the one that excludes nothing. The filtering
    // happens on this side anyway.
    let dispositions: Vec<&str> =
        if m.disposition_mask & USER_DISPOSITION_MASK_ALL == USER_DISPOSITION_MASK_ALL {
            UserDisposition::ALL
                .iter()
                .filter(|d| m.disposition_mask & disposition_bit(**d) != 0)
                .map(|d| d.as_str())
                .collect()
        } else {
            Vec::new()
        };

    let mut b = Builder::new();
    if m.uid_min > 0 {
        b = b.unsigned(min, m.uid_min);
    }
    if m.uid_max < UID_INVALID - 1 {
        b = b.unsigned(max, m.uid_max);
    }
    b = b.strv_non_empty("fuzzyNames", &m.fuzzy_names);
    if !m.uuid.is_null() {
        b = b.string("uuid", m.uuid.to_uuid_string().as_str());
    }
    json::merge_object(
        &mut query,
        &b.strv_non_empty("dispositionMask", dispositions).build(),
    )?;
    Ok(query)
}

fn query_append_uid_match(query: Value, m: Option<&UserDBMatch>) -> Result<Value> {
    query_append_match(query, m, "uidMin", "uidMax")
}

fn query_append_gid_match(query: Value, m: Option<&UserDBMatch>) -> Result<Value> {
    query_append_match(query, m, "gidMin", "gidMax")
}

const GET_USER_RECORD: &str = "io.systemd.UserDatabase.GetUserRecord";
const GET_GROUP_RECORD: &str = "io.systemd.UserDatabase.GetGroupRecord";
const GET_MEMBERSHIPS: &str = "io.systemd.UserDatabase.GetMemberships";

/// Runs a query for one record, with the other sources for when the services have none.
fn lookup<T>(
    iterator: &mut UserDBIterator,
    started: Result,
    process: fn(&mut UserDBIterator) -> Result<T>,
    fallbacks: impl FnOnce(&mut UserDBIterator) -> Result<T>,
) -> Result<T> {
    match started.and_then(|()| process(iterator)) {
        Ok(x) => Ok(x),
        // There is one, but it does not match. No other source changes that.
        Err(Errno::ENOEXEC) => Err(Errno::ENOEXEC),
        Err(_) => fallbacks(iterator),
    }
}

fn userdb_by_name_fallbacks(name: &str, iterator: &mut UserDBIterator) -> Result<UserRecord> {
    let flags = iterator.flags;
    if iterator.use_dropin(iterator.dropin_covered)
        && let Ok(u) = dropin_user_record_by_name(name, None, flags)
    {
        return Ok(u);
    }
    if iterator.use_nss(iterator.nss_covered)
        && iterator.block_nss_systemd().is_ok()
        && let Ok(u) = nss_user_record_by_name(name, !flags.contains(UserDBFlags::SUPPRESS_SHADOW))
    {
        return Ok(u);
    }
    if !flags.contains(UserDBFlags::DONT_SYNTHESIZE_INTRINSIC) {
        if name == "root" {
            return synthetic_root_user_build();
        }
        if name == NOBODY_USER_NAME && synthesize_nobody() {
            return synthetic_nobody_user_build();
        }
    }
    if !flags.contains(UserDBFlags::DONT_SYNTHESIZE_FOREIGN)
        && let Some(foreign_uid) = user_name_foreign_extract_uid(name)
    {
        return synthetic_foreign_user_build(foreign_uid);
    }
    Err(Errno::ESRCH)
}

/// `EINVAL` if the name is not valid. The match is always applied here as well, no matter how well
/// the services do that.
pub fn userdb_by_name(
    name: &str,
    m: Option<&UserDBMatch>,
    flags: UserDBFlags,
) -> Result<UserRecord> {
    if flags.contains(UserDBFlags::PARSE_NUMERIC)
        && let Ok(uid) = parse_uid(name)
    {
        return userdb_by_uid(uid, m, flags);
    }
    if !valid_user_group_name(name, ValidUserFlags::RELAX) {
        return Err(Errno::EINVAL);
    }

    let query = query_append_uid_match(Builder::new().string("userName", name).build(), m)?;
    let mut iterator = UserDBIterator::new(LookupWhat::User, flags);
    let sfilter = SocketFilter {
        username: Some(name),
        ..Default::default()
    };
    let r = iterator.start_query(GET_USER_RECORD, false, &query, Some(&sfilter));
    let ur = lookup(&mut iterator, r, UserDBIterator::process_user, |i| {
        userdb_by_name_fallbacks(name, i)
    })?;
    if ur.matches(m) {
        Ok(ur)
    } else {
        Err(Errno::ENOEXEC)
    }
}

fn userdb_by_uid_fallbacks(uid: uid_t, iterator: &mut UserDBIterator) -> Result<UserRecord> {
    let flags = iterator.flags;
    if iterator.use_dropin(iterator.dropin_covered)
        && let Ok(u) = dropin_user_record_by_uid(uid, None, flags)
    {
        return Ok(u);
    }
    if iterator.use_nss(iterator.nss_covered)
        && iterator.block_nss_systemd().is_ok()
        && let Ok(u) = nss_user_record_by_uid(uid, !flags.contains(UserDBFlags::SUPPRESS_SHADOW))
    {
        return Ok(u);
    }
    if !flags.contains(UserDBFlags::DONT_SYNTHESIZE_INTRINSIC) {
        if uid == 0 {
            return synthetic_root_user_build();
        }
        if uid == UID_NOBODY && synthesize_nobody() {
            return synthetic_nobody_user_build();
        }
    }
    if !flags.contains(UserDBFlags::DONT_SYNTHESIZE_FOREIGN) && uid_is_foreign(uid) {
        return synthetic_foreign_user_build(uid - FOREIGN_UID_BASE);
    }
    if flags.contains(UserDBFlags::SYNTHESIZE_NUMERIC) {
        return synthetic_numeric_user_build(uid);
    }
    Err(Errno::ESRCH)
}

pub fn userdb_by_uid(
    uid: uid_t,
    m: Option<&UserDBMatch>,
    flags: UserDBFlags,
) -> Result<UserRecord> {
    if !uid_is_valid(uid) {
        return Err(Errno::EINVAL);
    }
    let query = query_append_uid_match(Builder::new().unsigned("uid", uid).build(), m)?;
    let mut iterator = UserDBIterator::new(LookupWhat::User, flags);
    let sfilter = SocketFilter {
        uid: Some(uid),
        ..Default::default()
    };
    let r = iterator.start_query(GET_USER_RECORD, false, &query, Some(&sfilter));
    let ur = lookup(&mut iterator, r, UserDBIterator::process_user, |i| {
        userdb_by_uid_fallbacks(uid, i)
    })?;
    if ur.matches(m) {
        Ok(ur)
    } else {
        Err(Errno::ENOEXEC)
    }
}

/// All users, except the 64K foreign ones. See [`userdb_iterator_get`].
pub fn userdb_all(m: Option<&UserDBMatch>, flags: UserDBFlags) -> Result<UserDBIterator> {
    let query = query_append_uid_match(Value::NULL, m)?;
    let mut iterator = UserDBIterator::new(LookupWhat::User, flags);
    let qr = iterator.start_query(GET_USER_RECORD, true, &query, None);
    if iterator.use_nss(qr.is_ok() && iterator.nss_covered) {
        iterator.block_nss_systemd()?;
        iterator.nss_iterating = Some(NssIterator::Passwd(PasswdIterator::new()));
    }
    if iterator.use_dropin(qr.is_ok() && iterator.dropin_covered) {
        iterator.find_dropins("user", ConfFilesFlags::FILTER_MASKED);
    }
    started(iterator, qr)
}

/// An error of the services only matters if there is no other source.
fn started(iterator: UserDBIterator, qr: Result) -> Result<UserDBIterator> {
    match qr {
        Err(e) if iterator.nss_iterating.is_none() && iterator.dropins.is_empty() => Err(e),
        _ => Ok(iterator),
    }
}

fn userdb_iterator_get_one(iterator: &mut UserDBIterator) -> Result<UserRecord> {
    // NSS probably has the traditional sources, which are good to show first.
    if let Some(NssIterator::Passwd(passwd)) = &mut iterator.nss_iterating {
        match passwd.next() {
            Ok(Some(pw)) => {
                iterator.saw_user(Some(&pw.name), pw.uid);
                let mut incomplete = true;
                let mut spwd = None;
                if !iterator.flags.contains(UserDBFlags::SUPPRESS_SHADOW) {
                    let r = nss_spwd_for_passwd(&pw).inspect_err(|e| {
                        log_debug_errno!(
                            *e,
                            "Failed to acquire shadow entry for user {}, ignoring",
                            pw.name
                        );
                    });
                    incomplete = r.as_ref().is_err_and(|e| errno_is_privilege(*e));
                    spwd = r.ok();
                }
                let mut hr = nss_passwd_to_user_record(&pw, spwd.as_ref(), None)?;
                hr.incomplete = incomplete;
                iterator.n_found += 1;
                return Ok(hr);
            }
            Ok(None) => {}
            Err(e) => {
                log_debug_errno!(e, "Failure to iterate NSS user database, ignoring");
            }
        }
        iterator.nss_iterating = None;
    }

    while let Some((uid, i)) = iterator.next_dropin(".user", parse_uid)? {
        match dropin_user_record_by_uid(uid, Some(&i), iterator.flags) {
            Ok(u) => {
                iterator.n_found += 1;
                return Ok(u);
            }
            // Maybe somebody is just writing it.
            Err(e) => {
                log_debug_errno!(e, "Failed to parse user record for UID {uid}, ignoring");
            }
        }
    }

    iterator.process_user().or_else(|e| {
        if std::mem::take(&mut iterator.synthesize_root) {
            iterator.n_found += 1;
            return synthetic_root_user_build();
        }
        if std::mem::take(&mut iterator.synthesize_nobody) {
            iterator.n_found += 1;
            return synthetic_nobody_user_build();
        }
        // Errors do not matter if there was anything.
        Err(if iterator.n_found > 0 {
            Errno::ESRCH
        } else {
            e
        })
    })
}

/// The next user that matches. `ESRCH` at the end.
pub fn userdb_iterator_get(
    iterator: &mut UserDBIterator,
    m: Option<&UserDBMatch>,
) -> Result<UserRecord> {
    loop {
        let ur = userdb_iterator_get_one(iterator)?;
        if ur.matches(m) {
            return Ok(ur);
        }
    }
}

fn synthetic_root_group_build() -> Result<GroupRecord> {
    GroupRecord::build(
        Builder::new()
            .string("groupName", "root")
            .unsigned("gid", 0u32)
            .string("disposition", "intrinsic"),
    )
}

fn synthetic_nobody_group_build() -> Result<GroupRecord> {
    GroupRecord::build(
        Builder::new()
            .string("groupName", NOBODY_GROUP_NAME)
            .unsigned("gid", GID_NOBODY)
            .string("disposition", "intrinsic"),
    )
}

fn synthetic_foreign_group_build(foreign_gid: gid_t) -> Result<GroupRecord> {
    if !gid_is_valid(foreign_gid) || foreign_gid > 0xFFFF {
        return Err(Errno::ESRCH);
    }
    GroupRecord::build(
        Builder::new()
            .string("groupName", format!("foreign-{foreign_gid}").as_str())
            .string(
                "description",
                format!("Foreign System Image GID {foreign_gid}").as_str(),
            )
            .unsigned("gid", FOREIGN_UID_BASE + foreign_gid)
            .string("disposition", "foreign"),
    )
}

fn synthetic_numeric_group_build(gid: gid_t) -> Result<GroupRecord> {
    if gid == 0 || !gid_is_system(gid) {
        return Err(Errno::ESRCH);
    }
    GroupRecord::build(
        Builder::new()
            .string("groupName", format!("unknown-{gid}").as_str())
            .string("description", format!("Unknown System GID {gid}").as_str())
            .unsigned("gid", gid)
            .string("disposition", "system"),
    )
}

fn groupdb_by_name_fallbacks(name: &str, iterator: &mut UserDBIterator) -> Result<GroupRecord> {
    let flags = iterator.flags;
    if iterator.use_dropin(iterator.dropin_covered)
        && let Ok(g) = dropin_group_record_by_name(name, None, flags)
    {
        return Ok(g);
    }
    if iterator.use_nss(iterator.nss_covered)
        && iterator.block_nss_systemd().is_ok()
        && let Ok(g) = nss_group_record_by_name(name, !flags.contains(UserDBFlags::SUPPRESS_SHADOW))
    {
        return Ok(g);
    }
    if !flags.contains(UserDBFlags::DONT_SYNTHESIZE_INTRINSIC) {
        if name == "root" {
            return synthetic_root_group_build();
        }
        if name == NOBODY_GROUP_NAME && synthesize_nobody() {
            return synthetic_nobody_group_build();
        }
    }
    if !flags.contains(UserDBFlags::DONT_SYNTHESIZE_FOREIGN)
        && let Some(foreign_gid) = user_name_foreign_extract_uid(name)
    {
        return synthetic_foreign_group_build(foreign_gid);
    }
    Err(Errno::ESRCH)
}

pub fn groupdb_by_name(
    name: &str,
    m: Option<&UserDBMatch>,
    flags: UserDBFlags,
) -> Result<GroupRecord> {
    if flags.contains(UserDBFlags::PARSE_NUMERIC)
        && let Ok(gid) = parse_gid(name)
    {
        return groupdb_by_gid(gid, m, flags);
    }
    if !valid_user_group_name(name, ValidUserFlags::RELAX) {
        return Err(Errno::EINVAL);
    }

    let query = query_append_gid_match(Builder::new().string("groupName", name).build(), m)?;
    let mut iterator = UserDBIterator::new(LookupWhat::Group, flags);
    let sfilter = SocketFilter {
        groupname: Some(name),
        ..Default::default()
    };
    let r = iterator.start_query(GET_GROUP_RECORD, false, &query, Some(&sfilter));
    let gr = lookup(&mut iterator, r, UserDBIterator::process_group, |i| {
        groupdb_by_name_fallbacks(name, i)
    })?;
    if gr.matches(m) {
        Ok(gr)
    } else {
        Err(Errno::ENOEXEC)
    }
}

fn groupdb_by_gid_fallbacks(gid: gid_t, iterator: &mut UserDBIterator) -> Result<GroupRecord> {
    let flags = iterator.flags;
    if iterator.use_dropin(iterator.dropin_covered)
        && let Ok(g) = dropin_group_record_by_gid(gid, None, flags)
    {
        return Ok(g);
    }
    if iterator.use_nss(iterator.nss_covered)
        && iterator.block_nss_systemd().is_ok()
        && let Ok(g) = nss_group_record_by_gid(gid, !flags.contains(UserDBFlags::SUPPRESS_SHADOW))
    {
        return Ok(g);
    }
    if !flags.contains(UserDBFlags::DONT_SYNTHESIZE_INTRINSIC) {
        if gid == 0 {
            return synthetic_root_group_build();
        }
        if gid == GID_NOBODY && synthesize_nobody() {
            return synthetic_nobody_group_build();
        }
    }
    if !flags.contains(UserDBFlags::DONT_SYNTHESIZE_FOREIGN) && gid_is_foreign(gid) {
        return synthetic_foreign_group_build(gid - FOREIGN_UID_BASE);
    }
    if flags.contains(UserDBFlags::SYNTHESIZE_NUMERIC) {
        return synthetic_numeric_group_build(gid);
    }
    Err(Errno::ESRCH)
}

pub fn groupdb_by_gid(
    gid: gid_t,
    m: Option<&UserDBMatch>,
    flags: UserDBFlags,
) -> Result<GroupRecord> {
    if !gid_is_valid(gid) || gid == GID_INVALID {
        return Err(Errno::EINVAL);
    }
    let query = query_append_gid_match(Builder::new().unsigned("gid", gid).build(), m)?;
    let mut iterator = UserDBIterator::new(LookupWhat::Group, flags);
    let sfilter = SocketFilter {
        gid: Some(gid),
        ..Default::default()
    };
    let r = iterator.start_query(GET_GROUP_RECORD, false, &query, Some(&sfilter));
    let gr = lookup(&mut iterator, r, UserDBIterator::process_group, |i| {
        groupdb_by_gid_fallbacks(gid, i)
    })?;
    if gr.matches(m) {
        Ok(gr)
    } else {
        Err(Errno::ENOEXEC)
    }
}

/// All groups, except the 64K foreign ones. See [`groupdb_iterator_get`].
pub fn groupdb_all(m: Option<&UserDBMatch>, flags: UserDBFlags) -> Result<UserDBIterator> {
    let query = query_append_gid_match(Value::NULL, m)?;
    let mut iterator = UserDBIterator::new(LookupWhat::Group, flags);
    let qr = iterator.start_query(GET_GROUP_RECORD, true, &query, None);
    if iterator.use_nss(qr.is_ok() && iterator.nss_covered) {
        iterator.block_nss_systemd()?;
        iterator.nss_iterating = Some(NssIterator::Group(GroupIterator::new()));
    }
    if iterator.use_dropin(qr.is_ok() && iterator.dropin_covered) {
        iterator.find_dropins("group", ConfFilesFlags::FILTER_MASKED);
    }
    started(iterator, qr)
}

fn groupdb_iterator_get_one(iterator: &mut UserDBIterator) -> Result<GroupRecord> {
    if let Some(NssIterator::Group(group)) = &mut iterator.nss_iterating {
        match group.next() {
            Ok(Some(gr)) => {
                iterator.saw_group(Some(&gr.name), gr.gid);
                let mut incomplete = true;
                let mut sgrp = None;
                if !iterator.flags.contains(UserDBFlags::SUPPRESS_SHADOW) {
                    let r = nss_sgrp_for_group(&gr).inspect_err(|e| {
                        log_debug_errno!(
                            *e,
                            "Failed to acquire shadow entry for group {}, ignoring",
                            gr.name
                        );
                    });
                    incomplete = r.as_ref().is_err_and(|e| errno_is_privilege(*e));
                    sgrp = r.ok();
                }
                let mut g = nss_group_to_group_record(&gr, sgrp.as_ref(), None)?;
                g.incomplete = incomplete;
                iterator.n_found += 1;
                return Ok(g);
            }
            Ok(None) => {}
            Err(e) => {
                log_debug_errno!(e, "Failure to iterate NSS group database, ignoring");
            }
        }
        iterator.nss_iterating = None;
    }

    while let Some((gid, i)) = iterator.next_dropin(".group", parse_gid)? {
        match dropin_group_record_by_gid(gid, Some(&i), iterator.flags) {
            Ok(g) => {
                iterator.n_found += 1;
                return Ok(g);
            }
            Err(e) => {
                log_debug_errno!(e, "Failed to parse group record for GID {gid}, ignoring");
            }
        }
    }

    iterator.process_group().or_else(|e| {
        if std::mem::take(&mut iterator.synthesize_root) {
            iterator.n_found += 1;
            return synthetic_root_group_build();
        }
        if std::mem::take(&mut iterator.synthesize_nobody) {
            iterator.n_found += 1;
            return synthetic_nobody_group_build();
        }
        Err(if iterator.n_found > 0 {
            Errno::ESRCH
        } else {
            e
        })
    })
}

/// The next group that matches. `ESRCH` at the end.
pub fn groupdb_iterator_get(
    iterator: &mut UserDBIterator,
    m: Option<&UserDBMatch>,
) -> Result<GroupRecord> {
    loop {
        let gr = groupdb_iterator_get_one(iterator)?;
        if gr.matches(m) {
            return Ok(gr);
        }
    }
}

/// Starts a query for memberships, and says whether NSS still has to be asked.
fn membershipdb_start(iterator: &mut UserDBIterator, query: &Value) -> Result<(Result, bool)> {
    let qr = iterator.start_query(GET_MEMBERSHIPS, true, query, None);
    let nss = iterator.use_nss(qr.is_ok() && iterator.nss_covered);
    if nss {
        iterator.block_nss_systemd()?;
    }
    if iterator.use_dropin(qr.is_ok() && iterator.dropin_covered) {
        iterator.find_dropins(
            "membership",
            ConfFilesFlags::BASENAME | ConfFilesFlags::FILTER_MASKED_BY_SYMLINK,
        );
    }
    Ok((qr, nss))
}

/// The groups a user is in. See [`membershipdb_iterator_get`].
pub fn membershipdb_by_user(name: &str, flags: UserDBFlags) -> Result<UserDBIterator> {
    if !valid_user_group_name(name, ValidUserFlags::RELAX) {
        return Err(Errno::EINVAL);
    }
    let mut iterator = UserDBIterator::new(LookupWhat::Membership, flags);
    iterator.filter_user_name = Some(name.to_owned());
    let (qr, nss) = membershipdb_start(
        &mut iterator,
        &Builder::new().string("userName", name).build(),
    )?;
    if nss {
        iterator.nss_iterating = Some(NssIterator::Group(GroupIterator::new()));
    }
    started(iterator, qr)
}

/// The members of a group. See [`membershipdb_iterator_get`].
pub fn membershipdb_by_group(name: &str, flags: UserDBFlags) -> Result<UserDBIterator> {
    if !valid_user_group_name(name, ValidUserFlags::RELAX) {
        return Err(Errno::EINVAL);
    }
    let mut iterator = UserDBIterator::new(LookupWhat::Membership, flags);
    iterator.filter_group_name = Some(name.to_owned());
    let (qr, nss) = membershipdb_start(
        &mut iterator,
        &Builder::new().string("groupName", name).build(),
    )?;
    // An error is fine: the group might be one of a service, which was asked already.
    if nss && let Ok(gr) = nss_group_record_by_name(name, false) {
        iterator.members_of_group = Some(MembersOfGroup {
            group: name.to_owned(),
            members: gr.members.into(),
        });
    }
    match qr {
        Err(e)
            if iterator.dropins.is_empty()
                && iterator
                    .members_of_group
                    .as_ref()
                    .is_none_or(|m| m.members.is_empty()) =>
        {
            Err(e)
        }
        _ => Ok(iterator),
    }
}

/// All memberships. See [`membershipdb_iterator_get`].
pub fn membershipdb_all(flags: UserDBFlags) -> Result<UserDBIterator> {
    let mut iterator = UserDBIterator::new(LookupWhat::Membership, flags);
    let (qr, nss) = membershipdb_start(&mut iterator, &Value::NULL)?;
    if nss {
        iterator.nss_iterating = Some(NssIterator::Group(GroupIterator::new()));
    }
    started(iterator, qr)
}

/// The next group of NSS that has members, or has the one we look for.
fn next_nss_members(iterator: &mut UserDBIterator) -> Option<MembersOfGroup> {
    let Some(NssIterator::Group(group)) = &mut iterator.nss_iterating else {
        return None;
    };
    loop {
        match group.next() {
            Ok(Some(g)) => {
                let members = match &iterator.filter_user_name {
                    Some(user) if g.mem.contains(user) => vec![user.clone()],
                    Some(_) => continue,
                    None if g.mem.is_empty() => continue,
                    None => g.mem,
                };
                return Some(MembersOfGroup {
                    group: g.name,
                    members: members.into(),
                });
            }
            Ok(None) => return None,
            Err(e) => {
                log_debug_errno!(e, "Failure during NSS group iteration, ignoring");
                return None;
            }
        }
    }
}

/// The next pair of a user and a group. `ESRCH` at the end.
pub fn membershipdb_iterator_get(iterator: &mut UserDBIterator) -> Result<(String, String)> {
    loop {
        if iterator.members_of_group.is_none() {
            iterator.members_of_group = next_nss_members(iterator);
        }
        let Some(m) = &mut iterator.members_of_group else {
            break;
        };
        if let Some(user) = m.members.pop_front() {
            return Ok((user, m.group.clone()));
        }
        iterator.members_of_group = None;
    }
    iterator.nss_iterating = None;

    while let Some(i) = iterator.dropins.pop_front() {
        let Some((un, gn)) = i
            .strip_suffix(".membership")
            .and_then(|e| e.split_once(':'))
        else {
            continue;
        };
        let wanted = |name: &str, filter: &Option<String>| match filter {
            Some(filter) => name == filter,
            None => valid_user_group_name(name, ValidUserFlags::RELAX),
        };
        if wanted(un, &iterator.filter_user_name) && wanted(gn, &iterator.filter_group_name) {
            iterator.n_found += 1;
            return Ok((un.to_owned(), gn.to_owned()));
        }
    }

    match iterator.process() {
        Ok(Found::Membership(user, group)) => Ok((user, group)),
        Ok(_) => Err(Errno::EIO),
        Err(_) if iterator.n_found > 0 => Err(Errno::ESRCH),
        Err(e) => Err(e),
    }
}

/// The names of all members of a group, sorted.
pub fn membershipdb_by_group_strv(name: &str, flags: UserDBFlags) -> Result<Vec<String>> {
    let mut iterator = membershipdb_by_group(name, flags)?;
    let mut members = Vec::new();
    loop {
        match membershipdb_iterator_get(&mut iterator) {
            Ok((user, _)) => members.push(user),
            Err(Errno::ESRCH) => break,
            Err(e) => return Err(e),
        }
    }
    members.sort();
    members.dedup();
    Ok(members)
}

/// Tells the NSS module of systemd to stay out of lookups of this thread, or not to anymore.
#[cfg(libc_in_rust)]
pub fn userdb_block_nss_systemd(b: bool) -> Result {
    /// Its function, if the module is linked into this program. A reference in Rust would bring it into all of them.
    #[unsafe(naked)]
    extern "C" fn block() -> *const () {
        std::arch::naked_asm!(
            ".weak _nss_systemd_block",
            "mov rax, [rip + _nss_systemd_block@GOTPCREL]",
            "ret"
        )
    }
    let call = block();
    if call.is_null() {
        return Ok(());
    }
    // SAFETY: this is the signature the module has for this symbol.
    let call: extern "C" fn(bool) -> libc::c_int = unsafe { std::mem::transmute(call) };
    match call(b) {
        r if r < 0 => Err(Errno::from_raw(-r)),
        _ => Ok(()),
    }
}

/// Tells the NSS module of systemd to stay out of lookups of this thread, or not to anymore.
#[cfg(not(libc_in_rust))]
pub fn userdb_block_nss_systemd(b: bool) -> Result {
    use sd_basic::config::LIBDIR;
    use sd_basic::dlfcn_util::Library;
    use sd_basic::errno::strerror;
    use sd_basic::log::LOG_DEBUG;

    const MODULE: &str = sd_basic::const_concat!(LIBDIR, "/libnss_systemd.so.2");
    let dl = match Library::open(MODULE) {
        Ok(dl) => dl,
        // Nothing to complain about if it is not installed.
        Err((e, error)) => {
            let error = error.unwrap_or_else(|| strerror(e));
            log_debug_errno_field!(
                e,
                "Failed to dlopen(libnss_systemd.so.2), ignoring: {error}"
            );
            return Ok(());
        }
    };
    log_debug!("Loaded '{MODULE}' via dlopen()");
    let call = dl.symbol("_nss_systemd_block", LOG_DEBUG)?;
    // SAFETY: this is the signature the module has for this symbol.
    let call: unsafe extern "C" fn(bool) -> libc::c_int = unsafe { std::mem::transmute(call) };
    // SAFETY: only sets a flag of this thread.
    match unsafe { call(b) } {
        r if r < 0 => Err(Errno::from_raw(-r)),
        _ => Ok(()),
    }
}
