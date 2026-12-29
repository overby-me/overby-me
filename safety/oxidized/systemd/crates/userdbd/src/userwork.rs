//! systemd-userwork: `src/userdb/userwork.c`. A worker of systemd-userdbd.

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::process::ExitCode;

use nix::unistd::getppid;
use sd_basic::id128::{Id128, sd_id128_get_machine};
use sd_basic::time::{USEC_PER_SEC, Usec};
use sd_basic::user_util::{UID_INVALID, uid_is_valid};
use sd_basic::{Errno, Result, log_debug_errno, log_error_errno};
use sd_daemon_shared::worker::worker_run_full;
use sd_daemon_shared::{Daemon, VarlinkLink, application};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_userdb::group_record::GroupRecord;
use sd_userdb::user_record::{
    UserDBMatch, UserRecord, UserRecordLoadFlags, UserRecordMask, json_dispatch_dispositions_mask,
};
use sd_userdb::userdb::{
    UserDBFlags, groupdb_all, groupdb_by_gid, groupdb_by_name, groupdb_iterator_get,
    membershipdb_all, membershipdb_by_group, membershipdb_by_user, membershipdb_iterator_get,
    userdb_all, userdb_block_nss_systemd, userdb_by_name, userdb_by_uid, userdb_iterator_get,
};
use sd_varlink::interfaces::varlink_io_systemd_user_database::VL_INTERFACE_IO_SYSTEMD_USER_DATABASE;
use sd_varlink::json::{self, Builder, DispatchField, Value, VariantType};
use sd_varlink::varlink_util::varlink_server_new;
use sd_varlink::{MethodFlags, ServerFlags};

/// A client that says nothing for this long is not allowed to keep a worker busy.
const CONNECTION_IDLE_USEC: Usec = 15 * USEC_PER_SEC;

struct Context {
    daemon: Daemon<Self>,
}

application!(Context, daemon);

type Link = VarlinkLink<Context>;

const NO_RECORD_FOUND: &str = "io.systemd.UserDatabase.NoRecordFound";

/// `id` is a UID or a GID.
struct LookupParameters {
    name: Option<String>,
    id: u32,
    service: Option<String>,
    match_: UserDBMatch,
}

impl Default for LookupParameters {
    fn default() -> Self {
        Self {
            name: None,
            id: UID_INVALID,
            service: None,
            match_: UserDBMatch::default(),
        }
    }
}

static USER_DISPATCH_TABLE: &[DispatchField<LookupParameters>] = sd_varlink::dispatch_table! {
    LookupParameters;
    "uid",             _,                   json::dispatch_uid_gid,          id,                      0;
    "userName",        VariantType::String, json::dispatch_user_group_name,  name,                    json::RELAX;
    "service",         VariantType::String, json::dispatch_string,           service,                 0;
    "fuzzyNames",      VariantType::Array,  json::dispatch_strv,             match_.fuzzy_names,      0;
    "dispositionMask", VariantType::Array,  json_dispatch_dispositions_mask, match_.disposition_mask, 0;
    "uidMin",          _,                   json::dispatch_uid_gid,          match_.uid_min,          0;
    "uidMax",          _,                   json::dispatch_uid_gid,          match_.uid_max,          0;
    "uuid",            VariantType::String, json::dispatch_id128,            match_.uuid,             0;
};

static GROUP_DISPATCH_TABLE: &[DispatchField<LookupParameters>] = sd_varlink::dispatch_table! {
    LookupParameters;
    "gid",             _,                   json::dispatch_uid_gid,          id,                      0;
    "groupName",       VariantType::String, json::dispatch_user_group_name,  name,                    json::RELAX;
    "service",         VariantType::String, json::dispatch_string,           service,                 0;
    "fuzzyNames",      VariantType::Array,  json::dispatch_strv,             match_.fuzzy_names,      0;
    "dispositionMask", VariantType::Array,  json_dispatch_dispositions_mask, match_.disposition_mask, 0;
    "gidMin",          _,                   json::dispatch_uid_gid,          match_.uid_min,          0;
    "gidMax",          _,                   json::dispatch_uid_gid,          match_.uid_max,          0;
    "uuid",            VariantType::String, json::dispatch_id128,            match_.uuid,             0;
};

/// A record that does not say which service it is from is one that we made of what NSS returned.
fn add_nss_service(v: &mut Value, mid: Id128) -> Result {
    if v.get("service").is_some() {
        return Ok(());
    }
    let mid = mid.to_string();
    let mut status = v
        .get("status")
        .cloned()
        .unwrap_or_else(|| Builder::new().build());
    let mut z = status
        .get(&mid)
        .cloned()
        .unwrap_or_else(|| Builder::new().build());
    if z.get("service").is_some() {
        return Ok(());
    }
    json::set_field(&mut z, "service", "io.systemd.NameServiceSwitch".into())?;
    json::set_field(&mut status, &mid, z)?;
    json::set_field(v, "status", status)?;
    Ok(())
}

fn load_flags(trusted: bool) -> UserRecordLoadFlags {
    use UserRecordLoadFlags as F;
    let flags = F::REQUIRE_REGULAR
        | F::ALLOW_PER_MACHINE
        | F::ALLOW_BINDING
        | F::STRIP_SECRET
        | F::ALLOW_STATUS
        | F::ALLOW_SIGNATURE
        | F::PERMISSIVE;
    flags
        | if trusted {
            F::ALLOW_PRIVILEGED
        } else {
            F::STRIP_PRIVILEGED
        }
}

fn peer_uid(link: &Link) -> Option<libc::uid_t> {
    link.peer_uid()
        .map_err(|e| log_debug_errno!(e, "Unable to query peer UID, ignoring"))
        .ok()
}

/// Whether the client does not get everything there is: `before` and `after` are the masks of the record.
fn is_incomplete(incomplete: bool, before: UserRecordMask, after: UserRecordMask) -> bool {
    incomplete
        || before.contains(UserRecordMask::PRIVILEGED)
            && !after.contains(UserRecordMask::PRIVILEGED)
}

fn build_record_json(mut v: Value, incomplete: bool) -> Result<Value> {
    add_nss_service(&mut v, sd_id128_get_machine()?)?;
    Ok(Builder::new()
        .pair("record", v)
        .pair("incomplete", incomplete)
        .build())
}

fn build_user_json(link: &Link, ur: &UserRecord) -> Result<Value> {
    // Users may see the hashes of their own passwords, but no others.
    let trusted = peer_uid(link).is_some_and(|uid| uid == 0 || uid == ur.uid);
    let stripped = ur.clone_with(load_flags(trusted))?;
    let incomplete = is_incomplete(ur.incomplete, ur.mask, stripped.mask);
    build_record_json(stripped.json, incomplete)
}

fn build_group_json(link: &Link, gr: &GroupRecord) -> Result<Value> {
    let trusted = peer_uid(link) == Some(0);
    let stripped = gr.clone_with(load_flags(trusted))?;
    let incomplete = is_incomplete(gr.incomplete, gr.mask, stripped.mask);
    build_record_json(stripped.json, incomplete)
}

/// The clients choose where to look by the name of the service that they think they talk to.
fn userdb_flags_from_service(link: &Link, service: Option<&str>) -> Result<UserDBFlags> {
    let flags = match service {
        Some("io.systemd.NameServiceSwitch") => UserDBFlags::NSS_ONLY,
        Some("io.systemd.DropIn") => UserDBFlags::DROPIN_ONLY,
        Some("io.systemd.Multiplexer") => UserDBFlags::empty(),
        _ => {
            link.error("io.systemd.UserDatabase.BadService", Value::NULL)?;
            return Err(Errno::EINVAL);
        }
    };
    Ok(flags | UserDBFlags::AVOID_MULTIPLEXER)
}

/// The reply for a lookup that failed. After `ESRCH` the sentinel is sent.
fn lookup_failed(link: &Link, e: Errno, what: &str) -> Result {
    match e {
        Errno::ESRCH => Ok(()),
        Errno::ENOEXEC => link.error(
            "io.systemd.UserDatabase.NonMatchingRecordFound",
            Value::NULL,
        ),
        e => {
            log_debug_errno!(e, "{what} lookup failed abnormally");
            link.error("io.systemd.UserDatabase.ServiceNotAvailable", Value::NULL)
        }
    }
}

fn vl_method_get_user_record(
    _: &mut Context,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let mut p = LookupParameters::default();
    link.dispatch(parameters, USER_DISPATCH_TABLE, &mut p)?;
    let userdb_flags = userdb_flags_from_service(link, p.service.as_deref())?;
    link.set_sentinel(Some(NO_RECORD_FOUND))?;

    let m = Some(&p.match_);
    let hr = if let Some(name) = &p.name {
        userdb_by_name(name, m, userdb_flags)
    } else if uid_is_valid(p.id) {
        userdb_by_uid(p.id, m, userdb_flags)
    } else {
        let mut iterator = match userdb_all(m, userdb_flags) {
            // ENOLINK: we turned off Varlink, and hence did not check if there are services.
            Err(Errno::ESRCH | Errno::ENOLINK) => return Ok(()),
            r => r?,
        };
        loop {
            match userdb_iterator_get(&mut iterator, m) {
                Err(Errno::ESRCH) => return Ok(()),
                r => link.reply(build_user_json(link, &r?)?)?,
            }
        }
    };
    let hr = match hr {
        Ok(hr) => hr,
        Err(e) => return lookup_failed(link, e, "User"),
    };
    if uid_is_valid(p.id) && hr.uid != p.id
        || p.name
            .as_deref()
            .is_some_and(|name| !hr.matches_user_name(name))
    {
        return link.error(
            "io.systemd.UserDatabase.ConflictingRecordFound",
            Value::NULL,
        );
    }
    link.reply(build_user_json(link, &hr)?)
}

fn vl_method_get_group_record(
    _: &mut Context,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let mut p = LookupParameters::default();
    link.dispatch(parameters, GROUP_DISPATCH_TABLE, &mut p)?;
    let userdb_flags = userdb_flags_from_service(link, p.service.as_deref())?;
    link.set_sentinel(Some(NO_RECORD_FOUND))?;

    let m = Some(&p.match_);
    let g = if let Some(name) = &p.name {
        groupdb_by_name(name, m, userdb_flags)
    } else if uid_is_valid(p.id) {
        groupdb_by_gid(p.id, m, userdb_flags)
    } else {
        let mut iterator = match groupdb_all(m, userdb_flags) {
            Err(Errno::ESRCH | Errno::ENOLINK) => return Ok(()),
            r => r?,
        };
        loop {
            match groupdb_iterator_get(&mut iterator, m) {
                Err(Errno::ESRCH) => return Ok(()),
                r => link.reply(build_group_json(link, &r?)?)?,
            }
        }
    };
    let g = match g {
        Ok(g) => g,
        Err(e) => return lookup_failed(link, e, "Group"),
    };
    if uid_is_valid(p.id) && g.gid != p.id
        || p.name
            .as_deref()
            .is_some_and(|name| !g.matches_group_name(name))
    {
        return link.error(
            "io.systemd.UserDatabase.ConflictingRecordFound",
            Value::NULL,
        );
    }
    link.reply(build_group_json(link, &g)?)
}

#[derive(Default)]
struct MembershipLookupParameters {
    user_name: Option<String>,
    group_name: Option<String>,
    service: Option<String>,
}

static MEMBERSHIP_DISPATCH_TABLE: &[DispatchField<MembershipLookupParameters>] = sd_varlink::dispatch_table! {
    MembershipLookupParameters;
    "userName",  VariantType::String, json::dispatch_user_group_name, user_name,  json::RELAX;
    "groupName", VariantType::String, json::dispatch_user_group_name, group_name, json::RELAX;
    "service",   VariantType::String, json::dispatch_string,          service,    0;
};

fn vl_method_get_memberships(
    _: &mut Context,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let mut p = MembershipLookupParameters::default();
    link.dispatch(parameters, MEMBERSHIP_DISPATCH_TABLE, &mut p)?;
    let userdb_flags = userdb_flags_from_service(link, p.service.as_deref())?;
    link.set_sentinel(Some(NO_RECORD_FOUND))?;

    let iterator = match (&p.group_name, &p.user_name) {
        (Some(group), _) => membershipdb_by_group(group, userdb_flags),
        (None, Some(user)) => membershipdb_by_user(user, userdb_flags),
        (None, None) => membershipdb_all(userdb_flags),
    };
    let mut iterator = match iterator {
        Err(Errno::ESRCH | Errno::ENOLINK) => return Ok(()),
        r => r?,
    };
    loop {
        let (user_name, group_name) = match membershipdb_iterator_get(&mut iterator) {
            Err(Errno::ESRCH) => return Ok(()),
            r => r?,
        };
        // Both are given: the lookup was only by group.
        if let (Some(group), Some(user)) = (&p.group_name, &p.user_name)
            && (user_name != *user || group_name != *group)
        {
            continue;
        }
        let v = Builder::new()
            .string("userName", user_name.as_str())
            .string("groupName", group_name.as_str());
        link.reply(v)?;
    }
}

fn run(_: Vec<OsString>) -> Result<i32> {
    log_setup();
    worker_run_full(
        "systemd-userwork",
        "USERDB_FIXED_WORKER",
        CONNECTION_IDLE_USEC,
        |daemon| {
            let server = varlink_server_new(ServerFlags::empty());
            server
                .add_interface(&VL_INTERFACE_IO_SYSTEMD_USER_DATABASE)
                .map_err(|e| {
                    log_error_errno!(e, "Failed to add UserDatabase interface to varlink server")
                })?;
            server
                .bind_method_many(&[
                    (
                        "io.systemd.UserDatabase.GetUserRecord",
                        vl_method_get_user_record,
                    ),
                    (
                        "io.systemd.UserDatabase.GetGroupRecord",
                        vl_method_get_group_record,
                    ),
                    (
                        "io.systemd.UserDatabase.GetMemberships",
                        vl_method_get_memberships,
                    ),
                ])
                .map_err(|e| log_error_errno!(e, "Failed to bind methods"))?;
            // nss-systemd would ask userdbd for what we look up in NSS.
            userdb_block_nss_systemd(true)
                .map_err(|e| log_error_errno!(e, "Failed to disable userdb NSS compatibility"))?;
            if getppid().as_raw() == 1 {
                return Err(log_error_synthetic!(
                    Errno::ESRCH,
                    "Parent already died, exiting."
                ));
            }
            Ok((Context { daemon }, server))
        },
    )
}

fn main() -> ExitCode {
    main_function(run)
}
