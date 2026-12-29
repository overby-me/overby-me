//! The Varlink services: users of containers for the user database, machines and images.

use sd_basic::constants::VARLINK_PATH_MACHINED_USERDB;
use sd_basic::errno::errno_is_not_supported;
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::image_policy::IMAGE_POLICY_CONTAINER;
use sd_basic::os_util::{ImageClass, image_name_is_valid};
use sd_basic::path_lookup::runtime_directory_generic;
use sd_basic::pidref::pidref_is_set;
use sd_basic::runtime_scope::{RuntimeScope, runtime_scope_to_socket_mode};
use sd_basic::user_util::{
    NOLOGIN, UID_INVALID, UID_NOBODY, ValidUserFlags, parse_uid, uid_is_valid, valid_gecos,
    valid_user_group_name,
};
use sd_basic::xattr_util::xsetxattr;
use sd_basic::{Errno, Result, log_debug_errno, log_error_errno};
use sd_daemon_shared::AttachedServer;
use sd_machine_shared::discover_image::{
    Image, image_discover, image_find, image_is_read_only, image_read_metadata,
};
use sd_varlink::interfaces::varlink_io_systemd_machine::VL_INTERFACE_IO_SYSTEMD_MACHINE;
use sd_varlink::interfaces::varlink_io_systemd_machine_image::VL_INTERFACE_IO_SYSTEMD_MACHINE_IMAGE;
use sd_varlink::interfaces::varlink_io_systemd_service::{
    VL_INTERFACE_IO_SYSTEMD_SERVICE, varlink_method_get_environment, varlink_method_get_log_level,
    varlink_method_ping, varlink_method_set_log_level,
};
use sd_varlink::interfaces::varlink_io_systemd_user_database::VL_INTERFACE_IO_SYSTEMD_USER_DATABASE;
use sd_varlink::json::{self, Builder, DispatchField, DispatchFlags, RELAX, Value, VariantType};
use sd_varlink::varlink_util::varlink_server_new;
use sd_varlink::{
    ERROR_EXPECTED_MORE, MethodFlags, SERVER_MODE_MKDIR_0755, ServerFlags, dispatch_table,
};

use crate::image_varlink::*;
use crate::machine::{
    AcquireMetadata, Machine, MachineClass, MachineId, machine_get_uid_shift,
    machine_translate_gid, machine_translate_uid, should_acquire_metadata,
};
use crate::machine_varlink::*;
use crate::machined::{Link, Manager};
use crate::machined_core::{
    machine_get_addresses, machine_get_os_release, manager_find_machine_for_gid,
    manager_find_machine_for_uid, strv_pairs,
};
use crate::machined_resolve_hook::manager_varlink_init_resolve_hook;

// User database

const SERVICE: &str = "io.systemd.Machine";
const BAD_SERVICE: &str = "io.systemd.UserDatabase.BadService";
const NO_RECORD_FOUND: &str = "io.systemd.UserDatabase.NoRecordFound";
const ENUMERATION_NOT_SUPPORTED: &str = "io.systemd.UserDatabase.EnumerationNotSupported";
const CONFLICTING_RECORD_FOUND: &str = "io.systemd.UserDatabase.ConflictingRecordFound";

type Find = fn(&Manager, u32) -> Result<Option<(MachineId, u32)>>;

/// What is different for users and for groups.
struct IdKind {
    prefix: &'static str,
    what: &'static str,
    find: Find,
    translate: fn(&Machine, u32) -> Result<u32>,
}

const USERS: IdKind = IdKind {
    prefix: "vu-",
    what: "UID",
    find: manager_find_machine_for_uid,
    translate: machine_translate_uid,
};
const GROUPS: IdKind = IdKind {
    prefix: "vg-",
    what: "GID",
    find: manager_find_machine_for_gid,
    translate: machine_translate_gid,
};

struct Record {
    name: String,
    id: u32,
    /// Left out if it would not be valid.
    description: Option<String>,
}

fn describe(kind: &IdKind, id: u32, machine: &str) -> Option<String> {
    Some(format!("{} {id} of Container {machine}", kind.what)).filter(|d| valid_gecos(d))
}

/// `user_lookup_uid()`, `group_lookup_gid()`: `ESRCH` if there is none.
fn lookup_id(m: &Manager, kind: &IdKind, id: u32) -> Result<Record> {
    // The range of the host.
    if id < 0x10000 {
        return Err(Errno::ESRCH);
    }
    let (machine, converted) = (kind.find)(m, id)?.ok_or(Errno::ESRCH)?;
    let machine = &m[machine].name;
    let name = format!("{}{machine}-{converted}", kind.prefix);
    // It can be too long.
    if !valid_user_group_name(&name, ValidUserFlags::empty()) {
        return Err(Errno::ESRCH);
    }
    Ok(Record {
        name,
        id,
        description: describe(kind, converted, machine),
    })
}

/// `user_lookup_name()`, `group_lookup_name()`
fn lookup_name(m: &Manager, kind: &IdKind, name: &str) -> Result<Record> {
    if !valid_user_group_name(name, ValidUserFlags::empty()) {
        return Err(Errno::ESRCH);
    }
    let (mn, id) = name
        .strip_prefix(kind.prefix)
        .and_then(|e| e.rsplit_once('-'))
        .ok_or(Errno::ESRCH)?;
    let id = parse_uid(id).map_err(|_not_a_uid| Errno::ESRCH)?;
    let machine = m.machine_by_name(mn).map(|id| &m[id]).ok_or(Errno::ESRCH)?;
    if machine.class != Some(MachineClass::Container) {
        return Err(Errno::ESRCH);
    }
    Ok(Record {
        name: name.to_owned(),
        id: (kind.translate)(machine, id)?,
        description: describe(kind, id, &machine.name),
    })
}

struct UserdbParameters {
    user_name: Option<String>,
    group_name: Option<String>,
    id: u32,
    service: Option<String>,
}

impl UserdbParameters {
    fn dispatch(link: &Link, parameters: &Value, table: &[DispatchField<Self>]) -> Result<Self> {
        let mut p = Self {
            user_name: None,
            group_name: None,
            id: UID_INVALID,
            service: None,
        };
        link.dispatch(parameters, table, &mut p)?;
        if p.service.as_deref() != Some(SERVICE) {
            return Err(error(link, BAD_SERVICE));
        }
        Ok(p)
    }
}

fn lookup_record(
    m: &Manager,
    link: &Link,
    kind: &IdKind,
    id: u32,
    name: Option<&str>,
) -> Result<Record> {
    let r = if uid_is_valid(id) {
        lookup_id(m, kind, id)
    } else if let Some(name) = name {
        lookup_name(m, kind, name)
    } else {
        return Err(error(link, ENUMERATION_NOT_SUPPORTED));
    };
    match r {
        Err(Errno::ESRCH) => Err(error(link, NO_RECORD_FOUND)),
        Ok(r) if name.is_some_and(|n| n != r.name) => Err(error(link, CONFLICTING_RECORD_FOUND)),
        r => r,
    }
}

fn vl_method_get_user_record(
    m: &mut Manager,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    const TABLE: &[DispatchField<UserdbParameters>] = dispatch_table! { UserdbParameters;
        "uid", VariantType::Unsigned, json::dispatch_uid_gid, id, 0;
        "userName", VariantType::String, json::dispatch_user_group_name, user_name, RELAX;
        "service", VariantType::String, json::dispatch_string, service, 0;
    };
    let p = UserdbParameters::dispatch(link, parameters, TABLE)?;
    let r = lookup_record(m, link, &USERS, p.id, p.user_name.as_deref())?;
    let record = Builder::new()
        .string("userName", r.name.as_str())
        .unsigned("uid", r.id)
        .unsigned("gid", UID_NOBODY)
        .string_non_empty("realName", r.description.as_deref())
        .string("homeDirectory", "/")
        .string("shell", NOLOGIN)
        .boolean("locked", true)
        .string("service", SERVICE)
        .string("disposition", "container");
    link.reply(Builder::new().pair("record", record))
}

fn vl_method_get_group_record(
    m: &mut Manager,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    const TABLE: &[DispatchField<UserdbParameters>] = dispatch_table! { UserdbParameters;
        "gid", VariantType::Unsigned, json::dispatch_uid_gid, id, 0;
        "groupName", VariantType::String, json::dispatch_user_group_name, group_name, RELAX;
        "service", VariantType::String, json::dispatch_string, service, 0;
    };
    let p = UserdbParameters::dispatch(link, parameters, TABLE)?;
    let r = lookup_record(m, link, &GROUPS, p.id, p.group_name.as_deref())?;
    let record = Builder::new()
        .string("groupName", r.name.as_str())
        .unsigned("gid", r.id)
        .string_non_empty("description", r.description.as_deref())
        .string("service", SERVICE)
        .string("disposition", "container");
    link.reply(Builder::new().pair("record", record))
}

fn vl_method_get_memberships(
    _: &mut Manager,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    const TABLE: &[DispatchField<UserdbParameters>] = dispatch_table! { UserdbParameters;
        "userName", VariantType::String, json::dispatch_user_group_name, user_name, RELAX;
        "groupName", VariantType::String, json::dispatch_user_group_name, group_name, RELAX;
        "service", VariantType::String, json::dispatch_string, service, 0;
    };
    UserdbParameters::dispatch(link, parameters, TABLE)?;
    // Machines have no auxiliary groups.
    link.error(NO_RECORD_FOUND, Value::NULL)
}

// Machines and images

fn dispatch_acquire_metadata(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    am: &mut Option<AcquireMetadata>,
) -> Result {
    let from_string = |s: &str| AcquireMetadata::from_string_with_boolean(s, AcquireMetadata::Yes);
    json::dispatch_enum(name, v, flags, am, from_string)
}

/// `None` if it failed and that is to be ignored. If not, the client is told if the machine is not of the right kind.
fn metadata<T>(
    link: &Link,
    r: Result<T>,
    am: AcquireMetadata,
    what: &str,
    missing: (Errno, &str),
) -> Result<Option<T>> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(e) if am == AcquireMetadata::Graceful => {
            log_debug_errno!(e, "Failed to get {what} (graceful mode), ignoring");
            Ok(None)
        }
        Err(e) if e == missing.0 => Err(error(link, missing.1)),
        Err(e) if errno_is_not_supported(e) => Err(error(link, NOT_AVAILABLE)),
        Err(e) => Err(log_debug_errno!(e, "Failed to get {what}")),
    }
}

fn list_machine_one_and_maybe_read_metadata(
    link: &Link,
    m: &Machine,
    am: AcquireMetadata,
) -> Result {
    let (mut addresses, mut os_release, mut shift) = (Vec::new(), Vec::new(), UID_INVALID);
    if should_acquire_metadata(am) {
        let no_net = (Errno::ENONET, NO_PRIVATE_NETWORKING);
        addresses =
            metadata(link, machine_get_addresses(m), am, "addresses", no_net)?.unwrap_or_default();
        let no_os = (Errno::ENONET, NO_OS_RELEASE_INFORMATION);
        os_release =
            metadata(link, machine_get_os_release(m), am, "OS release", no_os)?.unwrap_or_default();
        let no_shift = (Errno::ENXIO, NO_UID_SHIFT);
        shift = metadata(link, machine_get_uid_shift(m), am, "UID shift", no_shift)?
            .unwrap_or(UID_INVALID);
    }
    let addresses: Vec<Value> = addresses
        .iter()
        .map(|a| {
            Builder::new()
                .integer_non_zero("ifindex", a.ifindex)
                .integer("family", a.family())
                .byte_array("address", &a.bytes())
                .build()
        })
        .collect();

    let mut v = Builder::new()
        .string("name", m.name.as_str())
        .id128_non_null("id", &m.id.bytes)
        .enumeration("class", m.class.map(MachineClass::as_str))
        .string_non_empty("service", m.service.as_deref())
        .string_non_empty("rootDirectory", m.root_directory.as_deref())
        .string_non_empty("unit", m.unit.as_deref())
        .string_non_empty("subgroup", m.subgroup.as_deref());
    for (name, pidref) in [("leader", &m.leader), ("supervisor", &m.supervisor)] {
        if pidref_is_set(pidref) {
            v = v.pidref_non_null(name, pidref)?;
        }
    }
    link.reply(
        v.dual_timestamp_non_null("timestamp", &m.timestamp)
            .unsigned_not_equal("vSockCid", m.vsock_cid, libc::VMADDR_CID_ANY)
            .string_non_empty("sshAddress", m.ssh_address.as_deref())
            .string_non_empty("sshPrivateKeyPath", m.ssh_private_key_path.as_deref())
            .string_non_empty("controlAddress", m.control_address.as_deref())
            .non_empty("addresses", addresses)
            .strv_env_pair_non_empty("OSRelease", strv_pairs(&os_release))
            .unsigned_not_equal("UIDShift", shift, UID_INVALID)
            .unsigned("UID", m.uid),
    )
}

#[derive(Default)]
struct ListParameters {
    machine: MachineLookup,
    acquire_metadata: Option<AcquireMetadata>,
}

fn vl_method_list(m: &mut Manager, link: &Link, parameters: &Value, flags: MethodFlags) -> Result {
    const TABLE: &[DispatchField<ListParameters>] = machine_table! { ListParameters;
        "acquireMetadata", VariantType::String, dispatch_acquire_metadata, acquire_metadata, 0;
    };
    let mut p = ListParameters::default();
    link.dispatch(parameters, TABLE, &mut p)?;
    let am = p.acquire_metadata.unwrap_or(AcquireMetadata::No);
    if should_acquire_metadata(am) {
        let details = [("name", p.machine.name.as_deref().unwrap_or("n/a"))];
        if !vl_verify(
            m,
            link,
            "org.freedesktop.machine1.inspect-machines",
            &details,
            None,
        )? {
            return Ok(());
        }
    }
    link.set_sentinel(Some(NO_SUCH_MACHINE))?;

    if p.machine.is_set() {
        return match p.machine.find(m, link) {
            Err(Errno::ESRCH) => Ok(()),
            Err(e) => Err(e),
            Ok(id) => list_machine_one_and_maybe_read_metadata(link, &m[id], am),
        };
    }
    if !flags.contains(MethodFlags::MORE) {
        return link.error(ERROR_EXPECTED_MORE, Value::NULL);
    }
    m.machines()
        .try_for_each(|(_, machine)| list_machine_one_and_maybe_read_metadata(link, machine, am))
}

fn list_image_one_and_maybe_read_metadata(
    m: &Manager,
    link: &Link,
    image: &mut Image,
    am: AcquireMetadata,
) -> Result {
    if should_acquire_metadata(am)
        && !image.metadata_valid
        && let Err(e) =
            image_read_metadata(image, None, Some(&IMAGE_POLICY_CONTAINER), m.runtime_scope)
    {
        if am != AcquireMetadata::Graceful {
            return Err(log_debug_errno!(e, "Failed to read image metadata"));
        }
        log_debug_errno!(e, "Failed to read image metadata (graceful mode), ignoring");
    }

    let mut v = Builder::new()
        .string("name", image.name.as_str())
        .string_non_empty("path", image.path.as_str())
        .string("type", image.image_type.as_str())
        .string("class", image.class.map(ImageClass::as_str))
        .boolean("readOnly", image_is_read_only(image))
        .unsigned_non_zero("creationTimestamp", image.crtime)
        .unsigned_non_zero("modificationTimestamp", image.mtime)
        .unsigned_not_equal("usage", image.usage, u64::MAX)
        .unsigned_not_equal("usageExclusive", image.usage_exclusive, u64::MAX)
        .unsigned_not_equal("limit", image.limit, u64::MAX)
        .unsigned_not_equal("limitExclusive", image.limit_exclusive, u64::MAX);
    if should_acquire_metadata(am) && image.metadata_valid {
        v = v
            .string_non_empty("hostname", image.hostname.as_deref())
            .id128_non_null("machineId", &image.machine_id.bytes)
            .strv_env_pair_non_empty("machineInfo", strv_pairs(&image.machine_info))
            .strv_env_pair_non_empty("OSRelease", strv_pairs(&image.os_release));
    }
    link.reply(v)
}

fn vl_method_list_images(
    m: &mut Manager,
    link: &Link,
    parameters: &Value,
    flags: MethodFlags,
) -> Result {
    #[derive(Default)]
    struct Parameters {
        image_name: Option<String>,
        acquire_metadata: Option<AcquireMetadata>,
    }
    const TABLE: &[DispatchField<Parameters>] = dispatch_table! { Parameters;
        "name", VariantType::String, json::dispatch_string, image_name, 0;
        "acquireMetadata", VariantType::String, dispatch_acquire_metadata, acquire_metadata, 0;
        "allowInteractiveAuthentication", VariantType::Boolean;
    };
    let mut p = Parameters::default();
    link.dispatch(parameters, TABLE, &mut p)?;
    let am = p.acquire_metadata.unwrap_or(AcquireMetadata::No);
    if should_acquire_metadata(am) {
        let details = [("name", p.image_name.as_deref().unwrap_or("n/a"))];
        if !vl_verify(
            m,
            link,
            "org.freedesktop.machine1.inspect-images",
            &details,
            None,
        )? {
            return Ok(());
        }
    }
    link.set_sentinel(Some(NO_SUCH_IMAGE))?;

    let scope = Some(m.runtime_scope);
    if let Some(name) = &p.image_name {
        if !image_name_is_valid(name) {
            return link.error_invalid_parameter_name("name");
        }
        return match image_find(scope, ImageClass::Machine, name, None) {
            Err(Errno::ENOENT) => Ok(()),
            Err(e) => Err(log_debug_errno!(e, "Failed to find image")),
            Ok(mut found) => list_image_one_and_maybe_read_metadata(m, link, &mut found, am),
        };
    }
    if !flags.contains(MethodFlags::MORE) {
        return link.error(ERROR_EXPECTED_MORE, Value::NULL);
    }
    let mut images = image_discover(scope, ImageClass::Machine, None)
        .map_err(|e| log_debug_errno!(e, "Failed to discover images"))?;
    images
        .values_mut()
        .try_for_each(|image| list_image_one_and_maybe_read_metadata(m, link, image, am))
}

fn attach(
    m: &mut Manager,
    s: sd_daemon_shared::VarlinkServer<Manager>,
) -> Result<AttachedServer<Manager>> {
    let mut attached = AttachedServer::new(s, 0, None);
    attached
        .watch_sockets(&mut m.daemon.event)
        .and_then(|()| attached.attach_connections(m))
        .map_err(|e| log_error_errno!(e, "Failed to attach varlink connection to event loop"))?;
    Ok(attached)
}

fn manager_varlink_init_userdb(m: &mut Manager) -> Result<AttachedServer<Manager>> {
    let s = varlink_server_new(ServerFlags::ACCOUNT_UID | ServerFlags::INHERIT_USERDATA);
    s.set_description("varlink-userdb");
    s.add_interface(&VL_INTERFACE_IO_SYSTEMD_USER_DATABASE)
        .map_err(|e| {
            log_error_errno!(e, "Failed to add UserDatabase interface to varlink server")
        })?;
    s.bind_method_many(&[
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
    .map_err(|e| log_error_errno!(e, "Failed to register varlink methods"))?;
    let path = VARLINK_PATH_MACHINED_USERDB;
    s.listen_address(path, 0o666 | SERVER_MODE_MKDIR_0755)
        .map_err(|e| log_error_errno!(e, "Failed to bind to varlink socket {path}"))?;

    // So that we are not asked for what cannot be ours.
    let ids = format!("{}-{}", 0x10000u32, 0xffff_fffeu32);
    for (name, value) in [
        ("user.userdb.uid", ids.as_str()),
        ("user.userdb.gid", &ids),
        ("user.userdb.username", "vu-*"),
        ("user.userdb.groupname", "vg-*"),
    ] {
        let _ = xsetxattr(AT_FDCWD, path, 0, name, value);
    }
    attach(m, s)
}

fn manager_varlink_init_machine(m: &mut Manager) -> Result<AttachedServer<Manager>> {
    let s = varlink_server_new(
        ServerFlags::ACCOUNT_UID
            | ServerFlags::INHERIT_USERDATA
            | ServerFlags::ALLOW_FD_PASSING_OUTPUT,
    );
    s.add_interface_many(&[
        &VL_INTERFACE_IO_SYSTEMD_MACHINE,
        &VL_INTERFACE_IO_SYSTEMD_MACHINE_IMAGE,
        &VL_INTERFACE_IO_SYSTEMD_SERVICE,
    ])
    .map_err(|e| {
        log_error_errno!(
            e,
            "Failed to add Machine and MachineImage interfaces to varlink server"
        )
    })?;
    s.bind_method_many(&[
        ("io.systemd.Machine.Register", vl_method_register),
        ("io.systemd.Machine.List", vl_method_list),
        ("io.systemd.Machine.Unregister", vl_method_unregister),
        ("io.systemd.Machine.Terminate", vl_method_terminate),
        ("io.systemd.Machine.Kill", vl_method_kill),
        ("io.systemd.Machine.Open", vl_method_open),
        (
            "io.systemd.Machine.OpenRootDirectory",
            vl_method_open_root_directory,
        ),
        ("io.systemd.Machine.MapFrom", vl_method_map_from),
        ("io.systemd.Machine.MapTo", vl_method_map_to),
        ("io.systemd.Machine.BindMount", vl_method_bind_mount),
        ("io.systemd.Machine.CopyFrom", vl_method_copy_from),
        ("io.systemd.Machine.CopyTo", vl_method_copy_to),
        ("io.systemd.MachineImage.List", vl_method_list_images),
        ("io.systemd.MachineImage.Update", vl_method_update_image),
        ("io.systemd.MachineImage.Clone", vl_method_clone_image),
        ("io.systemd.MachineImage.Remove", vl_method_remove_image),
        (
            "io.systemd.MachineImage.SetPoolLimit",
            vl_method_set_pool_limit,
        ),
        ("io.systemd.MachineImage.CleanPool", vl_method_clean_pool),
        ("io.systemd.service.Ping", varlink_method_ping),
        (
            "io.systemd.service.SetLogLevel",
            varlink_method_set_log_level,
        ),
        (
            "io.systemd.service.GetLogLevel",
            varlink_method_get_log_level,
        ),
        (
            "io.systemd.service.GetEnvironment",
            varlink_method_get_environment,
        ),
    ])
    .map_err(|e| log_error_errno!(e, "Failed to register varlink methods"))?;

    let n = s
        .listen_auto()
        .map_err(|e| log_error_errno!(e, "Failed to bind to passed Varlink sockets"))?;
    if n == 0 {
        let mode = runtime_scope_to_socket_mode(m.runtime_scope).ok_or(Errno::EINVAL)?;
        for (name, mode) in [
            ("Machine", mode | SERVER_MODE_MKDIR_0755),
            ("MachineImage", mode),
        ] {
            let path = runtime_directory_generic(
                m.runtime_scope,
                &format!("systemd/machine/io.systemd.{name}"),
            )
            .map_err(|e| log_error_errno!(e, "Failed to determine socket path"))?;
            s.listen_address(&path, mode).map_err(|e| {
                log_error_errno!(e, "Failed to bind to io.systemd.{name} varlink socket")
            })?;
        }
    }
    attach(m, s)
}

pub fn manager_varlink_init(m: &mut Manager) -> Result {
    // A user has neither a user database nor resolved.
    let system = m.runtime_scope == RuntimeScope::System;
    if system {
        m.varlink_userdb_server = Some(manager_varlink_init_userdb(m)?);
    }
    m.varlink_machine_server = Some(manager_varlink_init_machine(m)?);
    if system {
        m.varlink_resolve_hook_server = Some(manager_varlink_init_resolve_hook(m)?);
    }
    Ok(())
}

pub fn manager_varlink_done(m: &mut Manager) {
    for s in [
        m.varlink_userdb_server.take(),
        m.varlink_machine_server.take(),
        m.varlink_resolve_hook_server.take(),
    ]
    .into_iter()
    .flatten()
    {
        s.free(m);
    }
    m.query_filter_subscriptions.clear();
}
