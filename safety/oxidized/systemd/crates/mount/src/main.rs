//! systemd-mount and systemd-umount: `src/mount/mount-tool.c`

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::os::fd::AsFd;
use std::process::ExitCode;

use nix::sys::stat::{fstat, stat};
use sd_basic::argv_util::invoked_as;
use sd_basic::chase::{ChaseFlags, chase};
use sd_basic::env_util::secure_getenv;
use sd_basic::escape::xescape;
use sd_basic::fstab_util::{fstab_filter_options, fstab_node_to_udev_node};
use sd_basic::libmount_util::libmount_parse_mountinfo;
use sd_basic::log::{LOG_DEBUG, LOG_NOTICE};
use sd_basic::mountpoint_util::{
    NESTED_TMPFS_LIMITS, fstype_can_uid_gid, fstype_is_blockdev_backed, is_mount_point_at,
};
use sd_basic::parse_util::parse_boolean;
use sd_basic::path_util::{
    filename_is_valid, fsck_exists_for_fstype, is_device_path, path_equal, path_extract_filename,
    path_is_absolute, path_is_normalized, path_join, path_simplify,
};
use sd_basic::polkit_agent::polkit_agent_open_if_enabled;
use sd_basic::process_util::get_process_umask;
use sd_basic::stat_util::{inode_same, stat_verify_block};
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, Usec, parse_sec};
use sd_basic::unit_def::UnitType;
use sd_basic::unit_name::{unit_name_from_path, unit_name_from_path_instance};
use sd_basic::user_util::{UserCredsFlags, get_user_creds_ids};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_error_errno_field, log_full,
    log_info, log_warning_errno, log_warning_errno_field,
};
use sd_bus::bus_util::{BusTransport, bus_log_connect_error};
use sd_bus::{Bus, BusResult, Encode, Message, ObjectPath, RuntimeScope, Variant};
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_message_new_method_call};
use sd_bus_shared::bus_unit_util::bus_append_unit_property_assignment_many;
use sd_bus_shared::bus_util::{
    bus_connect_transport_systemd, bus_log_create_error, bus_log_parse_error,
};
use sd_bus_shared::bus_wait_for_jobs::{
    BusWaitForJobs, WaitJobsFlags, bus_wait_for_jobs_new, bus_wait_for_jobs_one,
};
use sd_bus_shared::parse_argument::parse_machine_argument;
use sd_device::{
    Device, DeviceEnumerator, log_device_debug_errno, log_device_error, log_device_error_errno,
};
use sd_shared::ansi_color::{ansi_highlight, ansi_normal};
use sd_shared::format_table::{Cell, Table, TableErsatz};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{
    HELP, HOST, INTROSPECT_CLI, JSON, MACHINE, NO_ASK_PASSWORD, NO_LEGEND, NO_PAGER, Opt, VERSION,
    option, option_group, option_long, option_short,
};
use sd_shared::pager::PagerFlags;
use sd_shared::parse_argument::{parse_boolean_argument, parse_json_argument};
use sd_shared::verbs::{Cli, CommandDescription, CommandFlags, Item, command};
use sd_varlink::json::FormatFlags;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Default,
    Mount,
    Automount,
    Umount,
    List,
}

struct Args {
    action: Action,
    no_block: bool,
    pager_flags: PagerFlags,
    legend: bool,
    full: bool,
    ask_password: bool,
    quiet: bool,
    transport: BusTransport,
    runtime_scope: RuntimeScope,
    host: Option<String>,
    discover: bool,
    mount_what: String,
    mount_where: Option<String>,
    mount_type: Option<String>,
    mount_options: Option<String>,
    description: Option<String>,
    property: Vec<String>,
    timeout_idle: Option<Usec>,
    automount_property: Vec<String>,
    bind_device: Option<bool>,
    owner: Option<(libc::uid_t, libc::gid_t)>,
    fsck: bool,
    aggressive_gc: bool,
    tmpfs: bool,
    json_format_flags: FormatFlags,
    canonicalize: bool,
    /// What to unmount.
    args: Vec<String>,
}

const ITEMS: &[Item<()>] = &[
    command(CommandDescription {
        names: &["systemd-mount"],
        abstract_: "Establish a mount or auto-mount point.",
        argspec: &[
            "WHAT [WHERE]",
            "--tmpfs [NAME] WHERE",
            "--list",
            "--umount WHAT|WHERE…",
        ],
        option_groups: Some(&["Common options", "Mount options"]),
        man_pages: &["systemd-mount(1)"],
        flags: CommandFlags::VERBS_SHARED,
        ..CommandDescription::EMPTY
    }),
    command(CommandDescription {
        names: &["systemd-umount"],
        abstract_: "Unmount one or more mount points.",
        argspec: &["WHAT|WHERE…"],
        option_groups: Some(&["Common options"]),
        man_pages: &["systemd-mount(1)"],
        flags: CommandFlags::VERBS_SHARED,
        ..CommandDescription::EMPTY
    }),
];

const OPTIONS: &[Opt] = &[
    option_group("Common options"),
    HELP,
    VERSION,
    option_long("user", "", "Run as user unit"),
    option_long("system", "", ""),
    HOST,
    MACHINE,
    option_long(
        "canonicalize",
        "BOOL",
        "Whether to canonicalize path before operation",
    ),
    option_long("no-block", "", "Do not wait until operation finished"),
    NO_PAGER,
    NO_LEGEND,
    option("l", "full", "", "Do not ellipsize output"),
    NO_ASK_PASSWORD,
    option(
        "q",
        "quiet",
        "",
        "Suppress informational messages during runtime",
    ),
    JSON,
    INTROSPECT_CLI,
    option_group("Mount options"),
    option_long("discover", "", "Discover mount device metadata"),
    option("t", "type", "TYPE", "File system type"),
    option("o", "options", "OPTIONS", "Mount options"),
    option_long("owner", "USER", "Add uid= and gid= options for USER"),
    option_long("fsck", "BOOL", "Run a file system check before mount"),
    option_long("description", "TEXT", "Description for unit"),
    option("p", "property", "NAME=VALUE", "Set mount unit property"),
    option_short("A", "", "Same as --automount=yes"),
    option_long("automount", "BOOL", "Create an automount point"),
    option_long("timeout-idle-sec", "SEC", "Specify automount idle timeout"),
    option_long(
        "automount-property",
        "NAME=VALUE",
        "Set automount unit property",
    ),
    option_long("bind-device", "", "Bind automount unit to device"),
    option_long("list", "", "List mountable block devices"),
    option("u", "umount", "", "Unmount mount points"),
    option_long("unmount", "", ""),
    option(
        "G",
        "collect",
        "",
        "Unload unit after it stopped, even when failed",
    ),
    option("T", "tmpfs", "", "Create a new tmpfs on the mount point"),
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// For `return log_error_errno(SYNTHETIC_ERRNO(EINVAL), ...)`.
macro_rules! invalid {
    ($($arg:tt)+) => { return Err(log_error_synthetic!(Errno::EINVAL, $($arg)+)) };
}

impl Args {
    /// Whether we look at the paths, or leave that to a service manager with other files.
    fn resolve_paths(&self) -> bool {
        self.transport == BusTransport::Local && self.canonicalize
    }

    fn require_absolute(&self, path: &str) -> Result<String> {
        if !path_is_absolute(path) {
            invalid!(
                "Path must be absolute when operating remotely or when canonicalization is turned off: {path}"
            );
        }
        Ok(path_simplify(path))
    }

    fn parse_where(&self, input: &str) -> Result<String> {
        if !self.resolve_paths() {
            return self.require_absolute(input);
        }
        chase(
            input,
            None,
            ChaseFlags::NONEXISTENT | ChaseFlags::TRIGGER_AUTOFS,
        )
        .map(|c| c.path)
        .map_err(|e| log_error_errno!(e, "Failed to make path {input} absolute"))
    }

    fn parse_what(&self, input: &str) -> Result<String> {
        if self
            .mount_type
            .as_deref()
            .is_some_and(|t| !fstype_is_blockdev_backed(t))
        {
            return Ok(input.to_string());
        }
        let p = if self.canonicalize {
            fstab_node_to_udev_node(input)
        } else {
            input.to_string()
        };
        if !self.resolve_paths() {
            return self.require_absolute(&p);
        }
        chase(&p, None, ChaseFlags::TRIGGER_AUTOFS)
            .map(|c| c.path)
            .map_err(|e| log_error_errno!(e, "Failed to chase path '{p}'"))
    }
}

/// None if there is nothing left to do.
#[expect(
    clippy::too_many_lines,
    reason = "one arm for each option, like in C's parse_argv()"
)]
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let name = secure_getenv("SYSTEMD_INVOKED_AS").filter(|e| !e.is_empty());
    let name = name
        .or_else(|| argv.first().map(|a| a.to_string_lossy().into_owned()))
        .unwrap_or_default();
    let is_umount = invoked_as(&name, "systemd-umount");
    let name = if is_umount {
        "systemd-umount"
    } else {
        "systemd-mount"
    };

    let mut args = Args {
        action: if is_umount {
            Action::Umount
        } else {
            Action::Default
        },
        no_block: false,
        pager_flags: PagerFlags::empty(),
        legend: true,
        full: false,
        ask_password: true,
        quiet: false,
        transport: BusTransport::Local,
        runtime_scope: RuntimeScope::System,
        host: None,
        discover: false,
        mount_what: String::new(),
        mount_where: None,
        mount_type: None,
        mount_options: None,
        description: None,
        property: Vec::new(),
        timeout_idle: None,
        automount_property: Vec::new(),
        bind_device: None,
        owner: None,
        fsck: true,
        aggressive_gc: false,
        tmpfs: false,
        json_format_flags: FormatFlags::OFF,
        canonicalize: true,
        args: Vec::new(),
    };

    #[expect(
        clippy::expect_used,
        reason = "both names are in the table, C has an assertion here"
    )]
    let command = CLI
        .find_command(Some(name))
        .expect("the command is declared");
    let mut opts = CLI.option_parser(argv).option_groups(command.option_groups);
    while let Some(c) = opts.option_parse()? {
        let arg = opts.optional_arg().unwrap_or("").to_string();
        match c {
            "help" => {
                return CLI
                    .command_print_help_name(name, Some(args.pager_flags))
                    .map(|_| None);
            }
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "user" => args.runtime_scope = RuntimeScope::User,
            "system" => args.runtime_scope = RuntimeScope::System,
            "host" => (args.transport, args.host) = (BusTransport::Remote, Some(arg)),
            "machine" => {
                (args.transport, args.host) =
                    (BusTransport::Machine, Some(parse_machine_argument(&arg)?));
            }
            "canonicalize" => {
                args.canonicalize = parse_boolean_argument("--canonicalize=", Some(&arg))?
            }
            "no-block" => args.no_block = true,
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "no-legend" => args.legend = false,
            "full" => args.full = true,
            "no-ask-password" => args.ask_password = false,
            "quiet" => args.quiet = true,
            "json" => match parse_json_argument(&arg)? {
                Some(flags) => args.json_format_flags = flags,
                None => return Ok(None),
            },
            "introspect-cli" => return CLI.introspect_cli(args.json_format_flags).map(|_| None),
            "discover" => args.discover = true,
            "type" => args.mount_type = Some(arg),
            "options" => args.mount_options = Some(arg),
            "owner" => match get_user_creds_ids(&arg, UserCredsFlags::empty()) {
                Ok((_, uid, gid)) => args.owner = Some((uid, gid)),
                Err(e @ Errno::EBADMSG) => {
                    return Err(log_error_synthetic!(
                        e,
                        "UID or GID of user {arg} are invalid."
                    ));
                }
                Err(e) => return Err(log_error_errno!(e, "Cannot use \"{arg}\" as owner")),
            },
            "fsck" => args.fsck = parse_boolean_argument("--fsck=", Some(&arg))?,
            "description" => args.description = Some(arg),
            "property" => args.property.push(arg),
            "A" => args.action = Action::Automount,
            "automount" => {
                let b = parse_boolean_argument("--automount=", Some(&arg))?;
                args.action = if b { Action::Automount } else { Action::Mount };
            }
            "timeout-idle-sec" => {
                let t = parse_sec(&arg).inspect_err(|e| {
                    log_error_errno_field!(e, "Failed to parse timeout: {arg}");
                })?;
                args.timeout_idle = Some(t);
            }
            "automount-property" => args.automount_property.push(arg),
            "bind-device" => args.bind_device = Some(true),
            "list" => args.action = Action::List,
            "umount" | "unmount" => args.action = Action::Umount,
            "collect" => args.aggressive_gc = true,
            "tmpfs" => args.tmpfs = true,
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }
    args.args = opts.args();
    let local = args.transport == BusTransport::Local;

    if args.runtime_scope == RuntimeScope::User {
        args.ask_password = false;
        if !local {
            invalid!("Execution in user context is not supported on non-local systems.");
        }
    }

    match args.action {
        Action::List => {
            if !args.args.is_empty() {
                invalid!("Too many arguments.");
            }
            if !local {
                return Err(log_error_synthetic!(
                    Errno::EOPNOTSUPP,
                    "Listing devices only supported locally."
                ));
            }
        }
        Action::Umount => {
            if args.args.is_empty() {
                invalid!("At least one argument required.");
            }
            if !args.resolve_paths() {
                for a in &args.args {
                    args.require_absolute(a)?;
                }
            }
        }
        _ => parse_mount_arguments(&mut args, local)?,
    }
    Ok(Some(args))
}

fn parse_mount_arguments(args: &mut Args, local: bool) -> Result {
    let (first, second) = match args.args.as_slice() {
        [] => invalid!("At least one argument required."),
        [first] => (first.clone(), None),
        [first, second] => (first.clone(), Some(second.clone())),
        _ => invalid!("More than two arguments are not allowed."),
    };

    if args.tmpfs {
        if args.discover {
            invalid!("--discover cannot be used in conjunction with --tmpfs.");
        }
        if second.is_none() {
            args.mount_what = "tmpfs".into();
            args.mount_where = Some(args.parse_where(&first)?);
        } else {
            args.mount_what = first;
        }
        let t = args.mount_type.get_or_insert_with(|| "tmpfs".into());
        if t != "tmpfs" {
            invalid!("--tmpfs requested with incompatible --type=, refusing: {t}");
        }
    } else {
        args.mount_what = args.parse_what(&first)?;
    }

    if let Some(second) = second {
        args.mount_where = Some(args.parse_where(&second)?);
    } else if !args.tmpfs {
        args.discover = true;
    }
    if args.discover && !local {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "Automatic mount location discovery is only supported locally."
        ));
    }

    let bound = fstab_filter_options(args.mount_options.as_deref(), &["x-systemd.device-bound"])
        .map_err(|e| {
            log_error_errno!(
                e,
                "Failed to parse mount options for x-systemd.device-bound="
            )
        })?;
    if let Some(value) = bound.values.first().filter(|v| !v.is_empty()) {
        let bound = parse_boolean(value).map_err(|e| {
            log_error_errno_field!(e, "Invalid x-systemd.device-bound= option: {value}")
        })?;
        // Then the automount unit shall not be bound to it either.
        if !bound {
            let level = if args.bind_device == Some(true) {
                LOG_NOTICE
            } else {
                LOG_DEBUG
            };
            log_full!(
                level,
                "x-systemd.device-bound=no set, automatically disabling --bind-device."
            );
            args.bind_device = Some(false);
        }
    }
    Ok(())
}

/// Appends an element of an array of properties.
fn append<T: Encode>(m: &mut Message, name: &str, value: T) -> Result {
    m.append(&(name, Variant(value)))
}

fn transient_unit_set_properties(
    args: &Args,
    m: &mut Message,
    t: UnitType,
    properties: &[String],
) -> Result {
    if let Some(d) = args.description.as_deref().filter(|d| !d.is_empty()) {
        append(m, "Description", d)?;
    }
    if args.bind_device == Some(true) && is_device_path(&args.mount_what) {
        let device_unit = unit_name_from_path(&args.mount_what, ".device")?;
        append(m, "After", [device_unit.as_str()])?;
        append(m, "BindsTo", [device_unit.as_str()])?;
    }
    if args.aggressive_gc {
        append(m, "CollectMode", "inactive-or-failed")?;
    }
    bus_append_unit_property_assignment_many(m, t, properties)
}

fn transient_mount_set_properties(args: &Args, m: &mut Message) -> Result {
    transient_unit_set_properties(args, m, UnitType::Mount, &args.property)?;
    append(m, "What", args.mount_what.as_str())?;
    if let Some(t) = &args.mount_type {
        append(m, "Type", t.as_str())?;
    }

    let mut options = Vec::new();
    if let Some((uid, gid)) = args.owner {
        options.push(format!("uid={uid},gid={gid}"));
    }
    if args.tmpfs {
        // The kernel's default is that of /tmp, which is wrong for most other directories. This is the
        // mode that mkdir would use, and there are limits.
        let mode = 0o777 & !get_process_umask(0)?;
        options.push(format!("mode=0{mode:o},nodev,nosuid{NESTED_TMPFS_LIMITS}"));
    }
    options.extend(args.mount_options.clone());
    if options.is_empty() {
        log_debug!("Not using any mount options");
    } else {
        let options = options.join(",");
        log_debug!("Using mount options: {options}");
        append(m, "Options", options)?;
    }

    if args.fsck {
        let fsck = unit_name_from_path_instance("systemd-fsck", &args.mount_what, ".service")?;
        append(m, "Requires", [fsck.as_str()])?;
        append(m, "After", [fsck.as_str()])?;
    }
    Ok(())
}

fn transient_automount_set_properties(args: &Args, m: &mut Message) -> Result {
    transient_unit_set_properties(args, m, UnitType::Automount, &args.automount_property)?;
    match args.timeout_idle {
        Some(t) if t != USEC_INFINITY => append(m, "TimeoutIdleUSec", t),
        _ => Ok(()),
    }
}

/// How to wait for a job, unless we do not want to. To be set up before the call that enqueues it.
fn watch_jobs(args: &Args, bus: &Bus) -> Result<Option<BusWaitForJobs>> {
    if args.no_block {
        return Ok(None);
    }
    bus_wait_for_jobs_new(bus)
        .map(Some)
        .map_err(|e| log_error_errno!(e, "Could not watch jobs"))
}

fn wait_for_job(args: &Args, w: Option<BusWaitForJobs>, reply: &Message) -> Result {
    let Some(mut w) = w else { return Ok(()) };
    let object = reply.read::<ObjectPath>().map_err(bus_log_parse_error)?;
    let flags = if args.quiet {
        WaitJobsFlags::empty()
    } else {
        WaitJobsFlags::LOG_ERROR
    };
    bus_wait_for_jobs_one(&mut w, object.as_str(), flags, &[])
}

fn log_unit(args: &Args, what: &str, unit: &str, path: &str) {
    if !args.quiet {
        let (on, off) = (ansi_highlight(), ansi_normal());
        log_info!("{what} unit {on}{unit}{off} for mount point: {on}{path}{off}");
    }
}

fn open_agent(args: &Args) {
    let _ = polkit_agent_open_if_enabled(args.transport == BusTransport::Local, args.ask_password);
}

fn start_transient(args: &Args, bus: &Bus, path: &str, automount: bool) -> Result {
    let w = watch_jobs(args, bus)?;
    let mount_unit = unit_name_from_path(path, ".mount");
    let (kind, unit) = if automount {
        let unit = unit_name_from_path(path, ".automount")
            .map_err(|e| log_error_errno!(e, "Failed to make automount unit name"))?;
        ("automount", unit)
    } else {
        (
            "mount",
            mount_unit
                .clone()
                .map_err(|e| log_error_errno!(e, "Failed to make mount unit name"))?,
        )
    };
    let mount_unit =
        mount_unit.map_err(|e| log_error_errno!(e, "Failed to make mount unit name"))?;

    let mut m = bus_message_new_method_call(bus, &BUS_SYSTEMD_MGR, "StartTransientUnit")
        .map_err(bus_log_create_error)?;
    let r = (|| -> Result {
        m.append(unit.as_str())?;
        m.append("fail")?;
        m.with_container(b'a', "(sv)", |m| {
            if automount {
                transient_automount_set_properties(args, m)
            } else {
                transient_mount_set_properties(args, m)
            }
        })?;
        m.with_container(b'a', "(sa(sv))", |m| {
            if !automount {
                return Ok(());
            }
            m.with_container(b'r', "sa(sv)", |m| {
                m.append(mount_unit.as_str())?;
                m.with_container(b'a', "(sv)", |m| transient_mount_set_properties(args, m))
            })
        })
    })();
    r.map_err(bus_log_create_error)?;

    open_agent(args);
    let reply = bus.call(m, 0).map_err(|e| {
        log_error_errno_field!(
            e.errno(),
            "Failed to start transient {kind} unit: {}",
            e.bus_error_message()
        )
    })?;
    wait_for_job(args, w, &reply)?;
    log_unit(args, "Started", &unit, path);
    Ok(())
}

fn find_mount_points_by_source(what: &str) -> Result<Vec<String>> {
    let table = libmount_parse_mountinfo()
        .map_err(|e| log_error_errno!(e, "Failed to parse /proc/self/mountinfo"))?;
    Ok(table
        .into_iter()
        .filter(|fs| path_equal(&fs.source, what))
        .map(|fs| fs.target)
        .collect())
}

fn find_loop_device(backing_file: &str) -> Result<Device> {
    let mut e = DeviceEnumerator::new();
    e.add_match_subsystem("block", true);
    e.add_match_property("ID_FS_USAGE", Some("filesystem"));
    e.add_match_sysname("loop*");
    e.add_match_sysattr("loop/backing_file", None, true);
    for dev in e.devices() {
        match dev.sysattr_safe_string("loop/backing_file") {
            Ok(s) if inode_same(&s, backing_file, 0) == Ok(true) => return Ok(dev),
            Ok(_) => {}
            Err(e) => {
                log_device_debug_errno!(
                    &dev,
                    e,
                    "Failed to read \"loop/backing_file\" sysattr, ignoring"
                );
            }
        }
    }
    Err(Errno::ENXIO)
}

fn stop_mount(args: &Args, bus: &Bus, path: &str, suffix: &str) -> Result {
    let w = watch_jobs(args, bus)?;
    let kind = &suffix[1..];
    let unit = unit_name_from_path(path, suffix)
        .map_err(|e| log_error_errno!(e, "Failed to make {kind} unit name from path '{path}'"))?;

    let mut m = bus_message_new_method_call(bus, &BUS_SYSTEMD_MGR, "StopUnit")
        .map_err(bus_log_create_error)?;
    m.append(unit.as_str())
        .and_then(|()| m.append("fail"))
        .map_err(bus_log_create_error)?;

    open_agent(args);
    let reply: BusResult<Message> = bus.call(m, 0);
    let reply = match reply {
        Ok(reply) => reply,
        // Not every mount point has one.
        Err(e) if kind == "automount" && e.has_name("org.freedesktop.systemd1.NoSuchUnit") => {
            return Ok(());
        }
        Err(e) => {
            return Err(log_error_errno_field!(
                e.errno(),
                "Failed to stop {kind} unit: {}",
                e.bus_error_message()
            ));
        }
    };
    wait_for_job(args, w, &reply)?;
    log_unit(args, "Stopped", &unit, path);
    Ok(())
}

fn stop_mounts(args: &Args, bus: &Bus, path: &str) -> Result {
    if path_equal(path, "/") {
        invalid!("Refusing to unmount root directory.");
    }
    if !path_is_normalized(path) {
        invalid!("Path contains non-normalized components: {path}");
    }
    stop_mount(args, bus, path, ".mount")?;
    stop_mount(args, bus, path, ".automount")
}

fn umount_by_device(args: &Args, bus: &Bus, dev: &Device) -> Result {
    let mut ret = Ok(());
    if let Ok(path) = dev.property_value("SYSTEMD_MOUNT_WHERE") {
        ret = stop_mounts(args, bus, &path);
    }
    for path in find_mount_points_by_source(&dev.devname()?)? {
        ret = ret.and(stop_mounts(args, bus, &path));
    }
    ret
}

fn umount_by_device_node(args: &Args, bus: &Bus, node: &str) -> Result {
    let dev = Device::new_from_devname(node)
        .map_err(|e| log_error_errno!(e, "Failed to get device from {node}"))?;
    let usage = dev.property_value("ID_FS_USAGE").map_err(|e| {
        log_device_error_errno!(&dev, e, "Failed to get \"ID_FS_USAGE\" device property")
    })?;
    if usage != "filesystem" {
        log_device_error!(&dev, "{node} does not contain a known file system.");
        return Err(Errno::EINVAL);
    }
    umount_by_device(args, bus, &dev)
}

fn umount_loop(args: &Args, bus: &Bus, backing_file: &str) -> Result {
    let dev = find_loop_device(backing_file).map_err(|e| {
        if e == Errno::ENXIO {
            log_error_synthetic!(e, "File {backing_file} is not mounted.")
        } else {
            log_error_errno!(e, "Can't get loop device for {backing_file}")
        }
    })?;
    umount_by_device(args, bus, &dev)
}

fn action_umount(args: &Args, bus: &Bus) -> Result {
    if !args.resolve_paths() {
        let mut r = Ok(());
        for arg in &args.args {
            r = r.and(stop_mounts(args, bus, &path_simplify(arg)));
        }
        return r;
    }

    let mut ret = Ok(());
    for arg in &args.args {
        let u = fstab_node_to_udev_node(arg);
        let (p, fd) = match chase(&u, None, ChaseFlags::TRIGGER_AUTOFS) {
            Ok(c) => (c.path, c.fd.ok_or(Errno::ENOENT)?),
            Err(e) => {
                ret = ret.and(Err(log_error_errno!(e, "Failed to chase path '{u}'")));
                continue;
            }
        };
        let st = fstat(&fd).map_err(|e| log_error_errno!(e, "Can't stat '{p}' (from {arg})"))?;
        let is_mount_point = is_mount_point_at(fd.as_fd(), "", 0);
        // It would keep the file system busy.
        drop(fd);

        let r = if is_mount_point == Ok(true) {
            stop_mounts(args, bus, &p)
        } else {
            if let Err(e) = is_mount_point {
                log_warning_errno!(e, "Failed to determine if '{u}' is a mount point, ignoring");
            }
            match st.st_mode & libc::S_IFMT {
                libc::S_IFDIR => stop_mounts(args, bus, &p),
                libc::S_IFBLK => umount_by_device_node(args, bus, &p),
                libc::S_IFREG => umount_loop(args, bus, &p),
                _ => Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Unknown file type for unmounting: {p} (from {arg})"
                )),
            }
        };
        ret = ret.and(r);
    }
    ret
}

fn get_label(d: &Device) -> Option<String> {
    d.property_value("ID_FS_LABEL")
        .or_else(|_| d.property_value("ID_PART_ENTRY_NAME"))
        .ok()
}

/// What the properties of the device say about anything that was not specified.
fn acquire_from_properties(args: &mut Args, d: &Device) {
    if args.mount_type.is_none()
        && let Ok(v) = d.property_value("ID_FS_TYPE")
    {
        log_debug!("Discovered type={v}");
        args.mount_type = Some(v);
    }
    if args.mount_options.is_none()
        && let Ok(v) = d.property_value("SYSTEMD_MOUNT_OPTIONS")
    {
        log_debug!("Discovered options={v}");
        args.mount_options = Some(v);
    }
}

fn acquire_mount_where(args: &mut Args, d: &Device) -> Result {
    if args.mount_where.is_some() {
        return Ok(());
    }
    let path = match d.property_value("SYSTEMD_MOUNT_WHERE") {
        Ok(v) => v,
        Err(_) => {
            let name = match get_label(d).or_else(|| d.model_string().ok()) {
                Some(name) => name,
                None => {
                    let Ok(dn) = d.devname() else { return Ok(()) };
                    path_extract_filename(&dn).map_err(|e| {
                        log_error_errno!(e, "Failed to extract file name from '{dn}'")
                    })?
                }
            };
            let escaped = xescape(name, "\\");
            if !filename_is_valid(&escaped) {
                return Ok(());
            }
            path_join(&["/run/media/system", &escaped])
        }
    };
    log_debug!("Discovered where={path}");
    args.mount_where = Some(path);
    Ok(())
}

fn acquire_mount_where_for_loop_dev(args: &mut Args, dev: &Device) -> Result {
    if args.mount_where.is_some() {
        return Ok(());
    }
    let node = dev.devname()?;
    let list = find_mount_points_by_source(&node)?;
    let [path] = list.as_slice() else {
        if list.is_empty() {
            log_device_error!(
                dev,
                "Can't find mount point of {node}. It is expected that {node} is already mounted on a place."
            );
        } else {
            log_device_error!(
                dev,
                "{node} is mounted on {} places. It is expected that {node} is mounted on a place.",
                list.len()
            );
        }
        return Err(Errno::EINVAL);
    };
    log_debug!("Discovered where={path}");
    args.mount_where = Some(path.clone());
    Ok(())
}

fn acquire_description(args: &mut Args, d: &Device) {
    if args.description.is_some() {
        return;
    }
    let model = d.model_string().ok();
    let label = get_label(d).or_else(|| d.property_value("ID_PART_ENTRY_NUMBER").ok());
    let description = [model, label]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
    if !description.is_empty() {
        log_debug!("Discovered description={description}");
        args.description = Some(description);
    }
}

/// Something that can be unplugged gets an automount point, so that it is rarely mounted.
fn acquire_removable(args: &mut Args, d: &Device) -> Result {
    if args.action != Action::Default && args.timeout_idle.is_some() && args.bind_device.is_some() {
        return Ok(());
    }
    let mut d = d.clone();
    loop {
        match d.sysattr_bool("removable") {
            Ok(false) => return Ok(()),
            Ok(true) => break,
            Err(Errno::ENOENT) => {}
            Err(e) => {
                return Err(log_device_debug_errno!(
                    &d,
                    e,
                    "Failed to read 'removable' sysattr"
                ));
            }
        }
        d = match d.parent() {
            Ok(parent) => parent,
            Err(Errno::ENODEV) => return Ok(()),
            Err(e) => return Err(e),
        };
        if !d.in_subsystem(&["block"])? {
            return Ok(());
        }
    }

    log_debug!("Discovered removable device.");
    if args.action == Action::Default {
        log_debug!("Automatically turning on automount.");
        args.action = Action::Automount;
    }
    if args.timeout_idle.is_none() {
        log_debug!("Setting idle timeout to 1s.");
        args.timeout_idle = Some(USEC_PER_SEC);
    }
    if args.bind_device.is_none() {
        log_debug!("Binding automount unit to device.");
        args.bind_device = Some(true);
    }
    Ok(())
}

fn discover_loop_backing_file(args: &mut Args) -> Result {
    let what = args.mount_what.clone();
    match find_loop_device(&what) {
        Ok(d) => {
            acquire_from_properties(args, &d);
            acquire_mount_where_for_loop_dev(args, &d)?;
            acquire_description(args, &d);
        }
        Err(Errno::ENXIO) => {
            if args.mount_where.is_some() {
                return Ok(());
            }
            let bn = path_extract_filename(&what).map_err(|e| {
                log_error_errno!(
                    e,
                    "Failed to extract file name from backing file path '{what}'"
                )
            })?;
            let escaped = xescape(bn, "\\");
            if !filename_is_valid(&escaped) {
                invalid!("Escaped name {escaped} is not a valid filename.");
            }
            let path = path_join(&["/run/media/system", &escaped]);
            log_debug!("Discovered where={path}");
            args.mount_where = Some(path);
        }
        Err(e) => return Err(log_error_errno!(e, "Can't get loop device for {what}")),
    }
    Ok(())
}

fn discover_device(args: &mut Args) -> Result {
    let what = args.mount_what.clone();
    let st = stat(what.as_str()).map_err(|e| log_error_errno!(e, "Can't stat {what}"))?;
    if st.st_mode & libc::S_IFMT == libc::S_IFREG {
        return discover_loop_backing_file(args);
    }
    stat_verify_block(&st).map_err(|e| {
        log_error_errno_field!(e, "Unsupported mount source type for --discover: {what}")
    })?;
    let d = Device::new_from_stat_rdev(&st)
        .map_err(|e| log_error_errno!(e, "Failed to get device from device number"))?;
    if d.property_value("ID_FS_USAGE").as_deref() != Ok("filesystem") {
        invalid!("{what} does not contain a known file system.");
    }
    acquire_from_properties(args, &d);
    acquire_mount_where(args, &d)?;
    acquire_description(args, &d);
    acquire_removable(args, &d)
}

fn list_devices(args: &Args) -> Result {
    let mut e = DeviceEnumerator::new();
    e.add_match_subsystem("block", true);
    e.add_match_property("ID_FS_USAGE", Some("filesystem"));

    let mut table = Table::new(&[
        "node", "diskseq", "path", "model", "wwn", "fstype", "label", "uuid",
    ]);
    if args.full {
        table.set_width(0);
    }
    table.set_sort(&[0]);
    table.set_ersatz_string(TableErsatz::Dash);

    for d in e.devices() {
        let property = |name: &str| Cell::opt_string(d.property_value(name).ok());
        table.add_many([
            d.devname().map_or_else(|_| Cell::empty(), Cell::path),
            d.diskseq().map_or_else(
                |e| {
                    log_debug_errno!(e, "Failed to get diskseq of block device, ignoring");
                    Cell::empty()
                },
                Cell::uint,
            ),
            property("ID_PATH"),
            Cell::opt_string(d.model_string().ok()),
            property("ID_WWN"),
            property("ID_FS_TYPE"),
            Cell::opt_string(get_label(&d)),
            property("ID_FS_UUID"),
        ]);
    }
    table.print_with_pager(args.json_format_flags, args.pager_flags, args.legend)
}

fn action_mount(args: &mut Args, bus: &Bus) -> Result {
    let is_path = args
        .mount_type
        .as_deref()
        .is_none_or(fstype_is_blockdev_backed);
    if is_path && !path_is_normalized(&args.mount_what) {
        invalid!(
            "Path contains non-normalized components: {}",
            args.mount_what
        );
    }
    if args.discover {
        discover_device(args)?;
    }

    let Some(path) = args.mount_where.clone() else {
        invalid!("Can't figure out where to mount {}.", args.mount_what);
    };
    if path_equal(&path, "/") {
        invalid!("Refusing to operate on root directory.");
    }
    if !path_is_normalized(&path) {
        invalid!("Path contains non-normalized components: {path}");
    }

    args.mount_type.take_if(|t| t == "auto");
    args.mount_options.take_if(|o| o == "defaults");
    if !is_device_path(&args.mount_what) {
        args.fsck = false;
    }
    if let Some(t) = &args.mount_type {
        if args.fsck && args.transport == BusTransport::Local {
            match fsck_exists_for_fstype(t) {
                Ok(true) => {}
                Ok(false) => {
                    log_debug!("Disabling file system check as fsck for {t} doesn't exist.");
                    args.fsck = false;
                }
                Err(e) => {
                    log_warning_errno_field!(
                        e,
                        "Couldn't determine whether fsck for {t} exists, proceeding anyway."
                    );
                }
            }
        }
        // Not every file system refuses options it does not know.
        if args.owner.is_some() && !fstype_can_uid_gid(t) {
            return Err(log_error_synthetic!(
                Errno::EOPNOTSUPP,
                "File system type {t} is not known to support uid=/gid=, refusing."
            ));
        }
    }
    start_transient(args, bus, &path, args.action == Action::Automount)
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let Some(mut args) = parse_argv(argv)? else {
        return Ok(0);
    };
    if args.action == Action::List {
        return list_devices(&args).map(|()| 0);
    }

    let bus =
        bus_connect_transport_systemd(args.transport, args.host.as_deref(), args.runtime_scope)
            .map_err(|e| bus_log_connect_error(e, args.transport, args.runtime_scope))?;
    bus.set_allow_interactive_authorization(args.ask_password);

    let r = if args.action == Action::Umount {
        action_umount(&args, &bus)
    } else {
        action_mount(&mut args, &bus)
    };
    bus.flush_close();
    r.map(|()| 0)
}

fn main() -> ExitCode {
    main_function(run)
}
