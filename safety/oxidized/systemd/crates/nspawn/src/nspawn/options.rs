//! The command line: what `parse_argv()` and `verify_arguments()` of nspawn.c do.

use std::ffi::OsString;
use std::io::Write;

use indexmap::IndexSet;
use nix::unistd::getuid;
use sd_basic::capability_util::*;
use sd_basic::cpu_set_util::{CpuSet, parse_cpu_set};
use sd_basic::env_util::{
    env_name_is_valid, env_value_is_valid, getenv, getenv_bool, strv_env_assign,
    strv_env_replace_passthrough,
};
use sd_basic::ether_addr_util::{EtherAddr, parse_ether_addr};
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fileio::read_full_file;
use sd_basic::hexdecoct::{unbase64mem, unhexmem};
use sd_basic::hostname_util::{ValidHostnameFlags, hostname_is_valid};
use sd_basic::id128::{Id128, id128_from_string_nonzero};
use sd_basic::image_policy::{ImagePolicy, parse_image_policy_argument};
use sd_basic::log::{LOG_DEBUG, LOG_NOTICE};
use sd_basic::machine_credential::{
    MachineCredentialContext, machine_credential_load, machine_credential_set,
};
use sd_basic::mountpoint_util::path_below_api_vfs;
use sd_basic::namespace_util::{
    NamespaceType, namespace_type_supported, parse_userns_uid_range, userns_supported,
};
use sd_basic::parse_helpers::parse_address_families;
use sd_basic::parse_util::{
    UserShell, parse_boolean, parse_oom_score_adjust, parse_size, parse_user_shell, safe_atou,
    safe_atou64,
};
use sd_basic::path_util::{path_equal, path_is_absolute, path_is_normalized, path_simplify};
use sd_basic::process_util::{PERSONALITY_INVALID, personality_from_string};
use sd_basic::rlimit_util::{
    RLIMIT_MAX, rlimit_from_string_harder, rlimit_parse, rlimit_to_string,
};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::seccomp_bpf::SeccompFilter;
use sd_basic::signal_util::{signal_from_string, signal_to_string};
use sd_basic::socket_util::ifname_valid;
use sd_basic::string_util::split_pair;
use sd_basic::strv::strv_uniq;
use sd_basic::terminal_util::isatty_safe;
use sd_basic::unit_name::{UnitNameMangle, unit_name_mangle_with_suffix};
use sd_basic::user_util::{GID_INVALID, UID_INVALID, ValidUserFlags, valid_user_group_name};
use sd_basic::volatile_util::VolatileMode;
use sd_basic::{
    Errno, Result, log_debug_errno, log_error_errno, log_error_errno_field, log_full, log_warning,
};
use sd_dissect::dissect_image::VeritySettings;
use sd_shared::log_error_synthetic;
use sd_shared::options::{
    HELP, INTROSPECT_CLI, NO_ASK_PASSWORD, NO_PAGER, Opt, OptionParser, OptionParserMode, VERSION,
    option, option_group, option_long, option_short,
};
use sd_shared::pager::PagerFlags;
use sd_shared::parse_argument::{
    parse_background_argument, parse_boolean_argument, parse_path_argument,
    parse_tristate_argument_with_auto,
};
use sd_shared::verbs::{Cli, CommandDescription, command};
use sd_varlink::json::FormatFlags;

use crate::nspawn_expose_ports::{ExposePort, expose_port_parse};
use crate::nspawn_mount::{
    CustomMount, MountSettingsMask, bind_mount_parse, has_custom_root_mount,
    inaccessible_mount_parse, overlay_mount_parse, pivot_root_parse, tmpfs_mount_parse,
};
use crate::nspawn_network::{
    InterfacePair, interface_pair_parse, ipvlan_pair_parse, macvlan_pair_parse,
    test_network_interfaces_initialized, veth_extra_parse,
};
use crate::nspawn_settings::{
    ConsoleMode, DEFAULT_UID_RANGE, DeviceNode, LinkJournal, ResolvConfMode, SettingsMask,
    StartMode, TimezoneMode, UserNamespaceMode, UserNamespaceOwnership, parse_link_journal,
    resolv_conf_mode_from_string, timezone_mode_from_string, user_namespace_ownership_from_string,
};

pub const CLONE_NS_FLAGS: i32 = libc::CLONE_NEWIPC | libc::CLONE_NEWPID | libc::CLONE_NEWUTS;

const fn cap(c: u32) -> u64 {
    1 << c
}

const DEFAULT_CAPABILITIES: u64 = cap(CAP_AUDIT_CONTROL)
    | cap(CAP_AUDIT_WRITE)
    | cap(CAP_CHOWN)
    | cap(CAP_DAC_OVERRIDE)
    | cap(CAP_DAC_READ_SEARCH)
    | cap(CAP_FOWNER)
    | cap(CAP_FSETID)
    | cap(CAP_IPC_OWNER)
    | cap(CAP_KILL)
    | cap(CAP_LEASE)
    | cap(CAP_LINUX_IMMUTABLE)
    | cap(CAP_MKNOD)
    | cap(CAP_NET_BIND_SERVICE)
    | cap(CAP_NET_BROADCAST)
    | cap(CAP_NET_RAW)
    | cap(CAP_SETFCAP)
    | cap(CAP_SETGID)
    | cap(CAP_SETPCAP)
    | cap(CAP_SETUID)
    | cap(CAP_SYS_ADMIN)
    | cap(CAP_SYS_BOOT)
    | cap(CAP_SYS_CHROOT)
    | cap(CAP_SYS_NICE)
    | cap(CAP_SYS_PTRACE)
    | cap(CAP_SYS_RESOURCE)
    | cap(CAP_SYS_TTY_CONFIG);

/// The `arg_*` variables of nspawn.c.
pub struct Args {
    pub directory: Option<String>,
    pub template: Option<String>,
    pub chdir: Option<String>,
    pub pivot_root_new: Option<String>,
    pub pivot_root_old: Option<String>,
    pub user: Option<String>,
    pub uid: libc::uid_t,
    pub gid: libc::gid_t,
    pub supplementary_gids: Vec<libc::gid_t>,
    pub uuid: Id128,
    /// The name that the host uses.
    pub machine: Option<String>,
    /// The name that the payload sees by default.
    pub hostname: Option<String>,
    pub selinux_context: Option<String>,
    pub selinux_apifs_context: Option<String>,
    pub slice: Option<String>,
    pub private_network: bool,
    pub read_only: bool,
    pub start_mode: StartMode,
    pub ephemeral: bool,
    pub link_journal: LinkJournal,
    pub link_journal_try: bool,
    pub caps_retain: u64,
    pub caps_ambient: u64,
    pub full_capabilities: CapabilityQuintet,
    pub custom_mounts: Vec<CustomMount>,
    pub setenv: Vec<String>,
    pub quiet: bool,
    pub register: Option<bool>,
    pub keep_unit: bool,
    pub network_interfaces: Vec<InterfacePair>,
    pub network_macvlan: Vec<InterfacePair>,
    pub network_ipvlan: Vec<InterfacePair>,
    pub network_veth: bool,
    pub network_veth_extra: Vec<InterfacePair>,
    pub network_bridge: Option<String>,
    pub network_zone: Option<String>,
    pub network_namespace_path: Option<String>,
    pub network_provided_mac: EtherAddr,
    pub pager_flags: PagerFlags,
    pub personality: u64,
    pub image: Option<String>,
    pub mstack: Option<String>,
    pub oci_bundle: Option<String>,
    pub volatile_mode: VolatileMode,
    pub expose_ports: Vec<ExposePort>,
    pub property: Vec<String>,
    pub property_message: Option<sd_bus::Message>,
    pub userns_mode: UserNamespaceMode,
    pub uid_shift: libc::uid_t,
    pub uid_range: libc::uid_t,
    pub delegate_container_ranges: u32,
    /// Always set after `verify_arguments()`.
    pub userns_ownership: Option<UserNamespaceOwnership>,
    pub kill_signal: i32,
    pub settings_mask: SettingsMask,
    pub settings_trusted: Option<bool>,
    pub parameters: Vec<String>,
    pub container_service_name: String,
    pub notify_ready: bool,
    pub use_cgns: bool,
    pub clone_ns_flags: i32,
    pub mount_settings: MountSettingsMask,
    pub verity_settings: VeritySettings,
    pub syscall_allow_list: Vec<String>,
    pub syscall_deny_list: Vec<String>,
    pub seccomp: Option<SeccompFilter>,
    pub rlimit: [Option<libc::rlimit>; RLIMIT_MAX],
    pub no_new_privileges: bool,
    pub oom_score_adjust: Option<i32>,
    pub cpu_set: CpuSet,
    pub resolv_conf: ResolvConfMode,
    pub timezone: TimezoneMode,
    pub console_width: u32,
    pub console_height: u32,
    pub extra_nodes: Vec<DeviceNode>,
    pub sysctl: Vec<String>,
    pub console_mode: Option<ConsoleMode>,
    pub credentials: MachineCredentialContext,
    pub bind_user: Vec<String>,
    pub bind_user_shell: Option<String>,
    pub bind_user_shell_copy: bool,
    pub bind_user_groups: Vec<String>,
    pub suppress_sync: bool,
    pub restrict_address_families: Option<IndexSet<i32>>,
    pub restrict_address_families_is_allowlist: bool,
    pub settings_filename: Option<String>,
    pub architecture: Option<sd_basic::architecture::Architecture>,
    pub image_policy: Option<ImagePolicy>,
    pub background: Option<String>,
    pub runtime_scope: RuntimeScope,
    pub cleanup: bool,
    pub ask_password: bool,
    pub forward_journal: Option<String>,
    pub forward_journal_max_use: Option<u64>,
    pub forward_journal_keep_free: Option<u64>,
    pub forward_journal_max_file_size: Option<u64>,
    pub forward_journal_max_files: Option<u64>,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            directory: None,
            template: None,
            chdir: None,
            pivot_root_new: None,
            pivot_root_old: None,
            user: None,
            uid: UID_INVALID,
            gid: GID_INVALID,
            supplementary_gids: Vec::new(),
            uuid: Id128::default(),
            machine: None,
            hostname: None,
            selinux_context: None,
            selinux_apifs_context: None,
            slice: None,
            private_network: false,
            read_only: false,
            start_mode: StartMode::Pid1,
            ephemeral: false,
            link_journal: LinkJournal::Auto,
            link_journal_try: false,
            caps_retain: DEFAULT_CAPABILITIES,
            caps_ambient: 0,
            full_capabilities: CapabilityQuintet::NULL,
            custom_mounts: Vec::new(),
            setenv: Vec::new(),
            quiet: false,
            register: None,
            keep_unit: false,
            network_interfaces: Vec::new(),
            network_macvlan: Vec::new(),
            network_ipvlan: Vec::new(),
            network_veth: false,
            network_veth_extra: Vec::new(),
            network_bridge: None,
            network_zone: None,
            network_namespace_path: None,
            network_provided_mac: EtherAddr::default(),
            pager_flags: PagerFlags::empty(),
            personality: PERSONALITY_INVALID,
            image: None,
            mstack: None,
            oci_bundle: None,
            volatile_mode: VolatileMode::No,
            expose_ports: Vec::new(),
            property: Vec::new(),
            property_message: None,
            userns_mode: UserNamespaceMode::No,
            uid_shift: UID_INVALID,
            uid_range: DEFAULT_UID_RANGE,
            delegate_container_ranges: 0,
            userns_ownership: None,
            kill_signal: 0,
            settings_mask: SettingsMask::empty(),
            settings_trusted: None,
            parameters: Vec::new(),
            container_service_name: "systemd-nspawn".to_string(),
            notify_ready: false,
            use_cgns: true,
            clone_ns_flags: CLONE_NS_FLAGS,
            mount_settings: MountSettingsMask::APPLY_APIVFS_RO | MountSettingsMask::APPLY_TMPFS_TMP,
            verity_settings: VeritySettings::default(),
            syscall_allow_list: Vec::new(),
            syscall_deny_list: Vec::new(),
            seccomp: None,
            rlimit: [None; RLIMIT_MAX],
            no_new_privileges: false,
            oom_score_adjust: None,
            cpu_set: CpuSet::default(),
            resolv_conf: ResolvConfMode::Auto,
            timezone: TimezoneMode::Auto,
            console_width: u32::MAX,
            console_height: u32::MAX,
            extra_nodes: Vec::new(),
            sysctl: Vec::new(),
            console_mode: None,
            credentials: MachineCredentialContext::default(),
            bind_user: Vec::new(),
            bind_user_shell: None,
            bind_user_shell_copy: false,
            bind_user_groups: Vec::new(),
            suppress_sync: false,
            restrict_address_families: None,
            restrict_address_families_is_allowlist: false,
            settings_filename: None,
            architecture: None,
            image_policy: None,
            background: None,
            runtime_scope: RuntimeScope::System,
            cleanup: false,
            ask_password: true,
            forward_journal: None,
            forward_journal_max_use: None,
            forward_journal_keep_free: None,
            forward_journal_max_file_size: None,
            forward_journal_max_files: None,
        }
    }
}

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option("q", "quiet", "", "Do not show status information"),
    NO_PAGER,
    option_long(
        "settings",
        "BOOLEAN",
        "Load additional settings from .nspawn file",
    ),
    option_long(
        "cleanup",
        "",
        "Clean up left-over mounts and underlying mount points used by the container",
    ),
    NO_ASK_PASSWORD,
    option_group("Image"),
    option("D", "directory", "PATH", "Root directory for the container"),
    option_long(
        "template",
        "PATH",
        "Initialize root directory from template directory, if missing",
    ),
    option(
        "x",
        "ephemeral",
        "",
        "Run container with snapshot of root directory, and remove it after exit",
    ),
    option(
        "i",
        "image",
        "PATH",
        "Root file system disk image (or device node) for the container",
    ),
    option_long(
        "image-policy",
        "POLICY",
        "Specify disk image dissection policy",
    ),
    option_long("mstack", "PATH", ""),
    option_long("oci-bundle", "PATH", "OCI bundle directory"),
    option_long("read-only", "", "Mount the root directory read-only"),
    option_long("volatile", "MODE", "Run the system in volatile mode").optional_arg(),
    option_long(
        "root-hash",
        "HASH",
        "Specify verity root hash for root disk image",
    ),
    option_long(
        "root-hash-sig",
        "SIG",
        "Specify pkcs7 signature of root hash for verity",
    ),
    option_long("verity-data", "PATH", "Specify hash device for verity"),
    option_long(
        "pivot-root",
        "PATH[:PATH]",
        "Pivot root to given directory in the container",
    ),
    option_group("Execution"),
    option(
        "a",
        "as-pid2",
        "",
        "Maintain a stub init as PID1, invoke binary as PID2",
    ),
    option("b", "boot", "", "Boot up full system (i.e. invoke init)"),
    option_long("chdir", "PATH", "Set working directory in the container"),
    option(
        "E",
        "setenv",
        "NAME[=VALUE]",
        "Pass an environment variable to PID 1",
    ),
    option(
        "u",
        "uid",
        "USER",
        "Run the command under specified user or UID",
    ),
    option_long(
        "kill-signal",
        "SIGNAL",
        "Select signal to use for shutting down PID 1",
    ),
    option_long(
        "notify-ready",
        "BOOLEAN",
        "Receive notifications from the child init process",
    ),
    option_long(
        "suppress-sync",
        "BOOLEAN",
        "Suppress any form of disk data synchronization",
    ),
    option_group("System Identity"),
    option(
        "M",
        "machine",
        "NAME",
        "Set the machine name for the container",
    ),
    option_long(
        "hostname",
        "NAME",
        "Override the hostname for the container",
    ),
    option_long(
        "uuid",
        "UUID",
        "Set a specific machine UUID for the container",
    ),
    option_group("Properties"),
    option(
        "S",
        "slice",
        "SLICE",
        "Place the container in the specified slice",
    ),
    option_long("property", "NAME=VALUE", "Set scope unit property"),
    option_long("register", "BOOLEAN", "Register container as machine"),
    option_long(
        "keep-unit",
        "",
        "Do not register a scope for the machine, reuse the service unit nspawn is running in",
    ),
    option_group("User Namespacing"),
    option_long(
        "private-users",
        "MODE",
        "Run within user namespace, configure UID/GID range",
    )
    .optional_arg(),
    option_long(
        "private-users-ownership",
        "MODE",
        "Adjust ('chown') or map ('map') OS tree ownership to private UID/GID range",
    ),
    option_long("private-users-chown", "MODE", "").optional_arg(),
    option_long(
        "private-users-delegate",
        "N",
        "Delegate N additional 64K UID/GID ranges for use by nested containers",
    ),
    option_short(
        "U",
        "",
        "Equivalent to --private-users=pick and --private-users-ownership=auto",
    ),
    option_group("Networking"),
    option_long("private-network", "", "Disable network in container"),
    option_long(
        "network-interface",
        "HOSTIF[:CONTAINERIF]",
        "Assign an existing network interface to the container",
    ),
    option_long(
        "network-macvlan",
        "HOSTIF[:CONTAINERIF]",
        "Create a macvlan network interface based on an existing network interface to the container",
    ),
    option_long(
        "network-ipvlan",
        "HOSTIF[:CONTAINERIF]",
        "Create an ipvlan network interface based on an existing network interface to the container",
    ),
    option(
        "n",
        "network-veth",
        "",
        "Add a virtual Ethernet connection between host and container",
    ),
    option_long(
        "network-veth-extra",
        "HOSTIF[:CONTAINERIF]",
        "Add an additional virtual Ethernet link between host and container",
    ),
    option_long(
        "network-bridge",
        "INTERFACE",
        "Add a virtual Ethernet connection to the container and attach it to an existing bridge on the host",
    ),
    option_long(
        "network-zone",
        "NAME",
        "Similar, but attach the new interface to an automatically managed bridge interface",
    ),
    option_long(
        "network-namespace-path",
        "PATH",
        "Set network namespace to the one represented by the specified kernel namespace file node",
    ),
    option(
        "p",
        "port",
        "[PROTOCOL:]HOSTPORT[:CONTAINERPORT]",
        "Expose a container IP port on the host",
    ),
    option_group("Security"),
    option_long(
        "capability",
        "CAP",
        "In addition to the default, retain specified capability",
    ),
    option_long(
        "drop-capability",
        "CAP",
        "Drop the specified capability from the default set",
    ),
    option_long(
        "ambient-capability",
        "CAP",
        "Sets the specified capability for the started process",
    ),
    option_long(
        "no-new-privileges",
        "BOOL",
        "Set PR_SET_NO_NEW_PRIVS flag for container payload",
    ),
    option_long(
        "system-call-filter",
        "LIST|~LIST",
        "Permit/prohibit specific system calls",
    ),
    option_long(
        "restrict-address-families",
        "LIST",
        "Restrict socket address families to the given allowlist",
    ),
    option(
        "Z",
        "selinux-context",
        "SECLABEL",
        "Set the SELinux security context to be used by processes in the container",
    ),
    option(
        "L",
        "selinux-apifs-context",
        "SECLABEL",
        "Set the SELinux security context to be used by API/tmpfs file systems in the container",
    ),
    option_group("Resources"),
    option_long(
        "rlimit",
        "NAME=LIMIT",
        "Set a resource limit for the payload",
    ),
    option_long(
        "oom-score-adjust",
        "VALUE",
        "Adjust the OOM score value for the payload",
    ),
    option_long(
        "cpu-affinity",
        "CPUS",
        "Adjust the CPU affinity of the container",
    ),
    option_long("personality", "ARCH", "Pick personality for this container"),
    option_group("Integration"),
    option_long(
        "resolv-conf",
        "MODE",
        "Select mode of /etc/resolv.conf initialization",
    ),
    option_long(
        "timezone",
        "MODE",
        "Select mode of /etc/localtime initialization",
    ),
    option_long(
        "link-journal",
        "MODE",
        "Link up guest journal, one of no, auto, guest, host, try-guest, try-host",
    ),
    option_short("j", "", "Equivalent to --link-journal=try-guest"),
    option_long(
        "forward-journal",
        "FILE|DIR",
        "Forward the container's journal to the host",
    ),
    option_long(
        "forward-journal-max-use",
        "BYTES",
        "Maximum disk space for forwarded journal",
    ),
    option_long(
        "forward-journal-keep-free",
        "BYTES",
        "Minimum disk space to keep free",
    ),
    option_long(
        "forward-journal-max-file-size",
        "BYTES",
        "Maximum size of individual journal files",
    ),
    option_long(
        "forward-journal-max-files",
        "N",
        "Maximum number of journal files to keep",
    ),
    option_group("Mounts"),
    option_long(
        "bind",
        "PATH[:PATH[:OPTIONS]]",
        "Bind mount a file or directory from the host into the container",
    ),
    option_long(
        "bind-ro",
        "PATH[:PATH[:OPTIONS]]",
        "Similar, but creates a read-only bind mount",
    ),
    option_long(
        "inaccessible",
        "PATH",
        "Over-mount file node with inaccessible node to mask it",
    ),
    option_long(
        "tmpfs",
        "PATH:[OPTIONS]",
        "Mount an empty tmpfs to the specified directory",
    ),
    option_long(
        "overlay",
        "PATH[:PATH...]:PATH",
        "Create an overlay mount from the host to the container",
    ),
    option_long(
        "overlay-ro",
        "PATH[:PATH...]:PATH",
        "Similar, but creates a read-only overlay mount",
    ),
    option_long("bind-user", "NAME", "Bind user from host to container"),
    option_long(
        "bind-user-shell",
        "BOOL|PATH",
        "Configure the shell to use for --bind-user= users",
    ),
    option_long(
        "bind-user-group",
        "GROUP",
        "Add an auxiliary group to --bind-user= users",
    ),
    option_group("Input/Output"),
    option_long(
        "console",
        "MODE",
        "Select how stdin/stdout/stderr and /dev/console are set up for the container",
    ),
    option("P", "pipe", "", "Equivalent to --console=pipe"),
    option_long("background", "COLOR", "Set ANSI color for background"),
    option_group("Credentials"),
    option_long(
        "set-credential",
        "ID:VALUE",
        "Pass a credential with literal value to container",
    ),
    option_long(
        "load-credential",
        "ID:PATH",
        "Load credential to pass to container from file or AF_UNIX stream socket",
    ),
    option_group("Other"),
    option_long("share-system", "", ""),
    option_long("user", "NAME", "Run in the user service manager scope").optional_arg(),
    option_long("system", "", "Run in the system service manager scope"),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: &[command(CommandDescription {
        names: &["systemd-nspawn"],
        abstract_: "Spawn a command or OS in a lightweight container.",
        argspec: &["[PATH] [ARGUMENTS…]"],
        man_pages: &["systemd-nspawn(1)"],
        ..CommandDescription::EMPTY
    })],
    options: OPTIONS,
};

/// For `return log_error_errno(SYNTHETIC_ERRNO(EINVAL), ...)`.
macro_rules! invalid {
    ($($arg:tt)+) => { return Err(log_error_synthetic!(Errno::EINVAL, $($arg)+)) };
}

/// What `help` as an argument prints.
fn puts<S: AsRef<str>>(lines: impl IntoIterator<Item = S>) {
    let mut out = sd_basic::stdio::stdout();
    for line in lines {
        let _ = writeln!(out, "{}", line.as_ref());
    }
}

fn parse_private_users(s: Option<&str>) -> Result<(UserNamespaceMode, libc::uid_t, libc::uid_t)> {
    use UserNamespaceMode as U;
    // Numbers are not booleans here.
    let boolean = match s {
        None => Some(true),
        Some(s) if s.bytes().all(|b| b.is_ascii_digit()) => None,
        Some(s) => parse_boolean(s).ok(),
    };
    Ok(match (boolean, s.unwrap_or_default()) {
        (Some(false), _) => (U::No, UID_INVALID, DEFAULT_UID_RANGE),
        // The range is that of the owner of the root directory.
        (Some(true), _) => (U::Fixed, UID_INVALID, DEFAULT_UID_RANGE),
        (_, "pick") => (U::Pick, UID_INVALID, DEFAULT_UID_RANGE),
        // Nothing is mapped really, but capabilities are isolated.
        (_, "identity") => (U::Fixed, 0, DEFAULT_UID_RANGE),
        (_, "managed") => (U::Managed, UID_INVALID, DEFAULT_UID_RANGE),
        (_, s) => {
            let (shift, range) = parse_userns_uid_range(s)?;
            (U::Fixed, shift, range)
        }
    })
}

/// `None` if the argument was "help".
fn parse_capability_spec(spec: &str) -> Result<Option<u64>> {
    let mut mask = 0;
    let mut p = Some(spec);
    while let Some(t) =
        extract_first_word(&mut p, Some(","), ExtractFlags::empty()).inspect_err(|e| {
            log_error_errno_field!(e, "Failed to parse capability {spec}.");
        })?
    {
        match t.as_str() {
            "help" => {
                puts((0..capability_list_length()).filter_map(capability_to_name));
                return Ok(None);
            }
            "all" => mask = u64::MAX,
            _ => {
                mask |= 1
                    << capability_from_name(&t).inspect_err(|e| {
                        log_error_errno_field!(e, "Failed to parse capability {t}.");
                    })?;
            }
        }
    }
    Ok(Some(mask))
}

/// `None` if there is nothing left to do.
#[expect(
    clippy::too_many_lines,
    reason = "one branch per option, as in nspawn.c"
)]
pub fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut args = Args::default();
    let mut opts: OptionParser = CLI
        .option_parser(argv)
        .mode(OptionParserMode::StopAtFirstNonoption);

    let (mut plus, mut minus) = (0, 0);
    let (mut mask_all_settings, mut mask_no_settings) = (false, false);
    let mut runtime_scope = None;
    // None if it depends on the runtime scope.
    let mut userns_mode = None;

    while let Some(name) = opts.option_parse()? {
        let arg = opts.optional_arg().map(str::to_string);
        let a = arg.as_deref().unwrap_or_default();
        let mask = &mut args.settings_mask;
        match name {
            "help" => return CLI.command_print_help(Some(args.pager_flags)).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "quiet" => args.quiet = true,
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "settings" => {
                // yes, no and trusted are about files in general and which settings of them count,
                // override lets files win over the command line.
                (mask_all_settings, mask_no_settings, args.settings_trusted) =
                    match (parse_boolean(a), a) {
                        (Ok(true), _) => (false, false, None),
                        (Ok(false), _) => (true, false, Some(false)),
                        (Err(_), "trusted") => (false, false, Some(true)),
                        (Err(_), "override") => (false, true, None),
                        (Err(e), _) => {
                            return Err(log_error_errno_field!(
                                e,
                                "Failed to parse --settings= argument: {a}"
                            ));
                        }
                    };
            }
            "cleanup" => args.cleanup = true,
            "no-ask-password" => args.ask_password = false,

            "directory" => {
                args.directory = parse_path_argument(a, false)?;
                *mask |= SettingsMask::DIRECTORY;
            }
            "template" => {
                args.template = parse_path_argument(a, false)?;
                *mask |= SettingsMask::DIRECTORY;
            }
            "ephemeral" => {
                args.ephemeral = true;
                *mask |= SettingsMask::EPHEMERAL;
            }
            "image" => {
                args.image = parse_path_argument(a, false)?;
                *mask |= SettingsMask::DIRECTORY;
            }
            "image-policy" => args.image_policy = Some(parse_image_policy_argument(a)?),
            "mstack" => {
                args.mstack = parse_path_argument(a, false)?;
                *mask |= SettingsMask::DIRECTORY;
            }
            "oci-bundle" => args.oci_bundle = parse_path_argument(a, false)?,
            "read-only" => {
                args.read_only = true;
                *mask |= SettingsMask::READ_ONLY;
            }
            "volatile" => {
                args.volatile_mode = match arg.as_deref() {
                    None => VolatileMode::Yes,
                    Some("help") => {
                        puts(VolatileMode::ALL.iter().map(|m| m.as_str()));
                        return Ok(None);
                    }
                    Some(a) => VolatileMode::parse(a).ok_or_else(|| {
                        log_error_synthetic!(
                            Errno::EINVAL,
                            "Failed to parse --volatile= argument: {a}"
                        )
                    })?,
                };
                *mask |= SettingsMask::VOLATILE_MODE;
            }
            "root-hash" => {
                let k = unhexmem(a).inspect_err(|e| {
                    log_error_errno_field!(e, "Failed to parse root hash: {a}");
                })?;
                if k.len() < size_of::<Id128>() {
                    invalid!("Root hash must be at least 128-bit long: {a}");
                }
                args.verity_settings.root_hash = k;
            }
            "root-hash-sig" => {
                args.verity_settings.root_hash_sig = match a.strip_prefix("base64:") {
                    Some(value) => unbase64mem(value).map_err(|e| {
                        log_error_errno!(e, "Failed to parse root hash signature '{a}'")
                    })?,
                    None => read_full_file(a).map_err(|e| {
                        log_error_errno!(e, "Failed to parse root hash signature file '{a}'")
                    })?,
                };
            }
            "verity-data" => args.verity_settings.data_path = parse_path_argument(a, false)?,
            "pivot-root" => {
                let (new, old) = pivot_root_parse(a).map_err(|e| {
                    log_error_errno!(e, "Failed to parse --pivot-root= argument {a}")
                })?;
                (args.pivot_root_new, args.pivot_root_old) = (Some(new), old);
                *mask |= SettingsMask::PIVOT_ROOT;
            }

            "as-pid2" => {
                if args.start_mode == StartMode::Boot {
                    invalid!("--boot and --as-pid2 may not be combined.");
                }
                args.start_mode = StartMode::Pid2;
                *mask |= SettingsMask::START_MODE;
            }
            "boot" => {
                if args.start_mode == StartMode::Pid2 {
                    invalid!("--boot and --as-pid2 may not be combined.");
                }
                args.start_mode = StartMode::Boot;
                *mask |= SettingsMask::START_MODE;
            }
            "chdir" => {
                if !path_is_absolute(a) {
                    invalid!("Working directory {a} is not an absolute path.");
                }
                let wd = path_simplify(a);
                if !path_is_normalized(&wd) {
                    invalid!("Working directory path is not normalized: {wd}");
                }
                if path_below_api_vfs(&wd) {
                    invalid!("Working directory is below API VFS, refusing: {wd}");
                }
                args.chdir = Some(wd);
                *mask |= SettingsMask::WORKING_DIRECTORY;
            }
            "setenv" => {
                strv_env_replace_passthrough(&mut args.setenv, a)
                    .map_err(|e| log_error_errno!(e, "Cannot assign environment variable {a}"))?;
                *mask |= SettingsMask::ENVIRONMENT;
            }
            "uid" => {
                args.user = arg;
                *mask |= SettingsMask::USER;
            }
            "kill-signal" => {
                if a == "help" {
                    puts((0..=libc::SIGRTMAX()).map(signal_to_string));
                    return Ok(None);
                }
                args.kill_signal = signal_from_string(a).inspect_err(|e| {
                    log_error_errno_field!(e, "Cannot parse signal: {a}");
                })?;
                *mask |= SettingsMask::KILL_SIGNAL;
            }
            "notify-ready" => {
                args.notify_ready = parse_boolean_argument("--notify-ready=", Some(a))?;
                *mask |= SettingsMask::NOTIFY_READY;
            }
            "suppress-sync" => {
                args.suppress_sync = parse_boolean_argument("--suppress-sync=", Some(a))?;
                *mask |= SettingsMask::SUPPRESS_SYNC;
            }

            "machine" => {
                if !a.is_empty() && !hostname_is_valid(a, ValidHostnameFlags::empty()) {
                    invalid!("Invalid machine name: {a}");
                }
                args.machine = arg;
            }
            "hostname" => {
                if !a.is_empty() && !hostname_is_valid(a, ValidHostnameFlags::empty()) {
                    invalid!("Invalid hostname: {a}");
                }
                args.hostname = arg;
                *mask |= SettingsMask::HOSTNAME;
            }
            "uuid" => {
                args.uuid = id128_from_string_nonzero(a).map_err(|e| match e {
                    Errno::ENXIO => {
                        log_error_synthetic!(Errno::EINVAL, "Machine UUID may not be all zeroes.")
                    }
                    e => log_error_errno_field!(e, "Invalid UUID: {a}"),
                })?;
                *mask |= SettingsMask::MACHINE_ID;
            }

            "slice" => {
                args.slice = Some(
                    unit_name_mangle_with_suffix(a, None, UnitNameMangle::WARN, ".slice")
                        .map_err(|_e| sd_basic::log_oom!())?,
                );
                *mask |= SettingsMask::SLICE;
            }
            "property" => args.property.push(a.to_string()),
            "register" => args.register = parse_tristate_argument_with_auto("--register=", a)?,
            "keep-unit" => args.keep_unit = true,

            "private-users" => {
                let (mode, shift, range) = parse_private_users(arg.as_deref())?;
                (userns_mode, args.uid_shift, args.uid_range) = (Some(mode), shift, range);
                *mask |= SettingsMask::USERNS;
            }
            "private-users-ownership" => {
                if a == "help" {
                    puts(UserNamespaceOwnership::ALL.iter().map(|m| m.as_str()));
                    return Ok(None);
                }
                args.userns_ownership =
                    Some(user_namespace_ownership_from_string(a).ok_or_else(|| {
                        log_error_errno_field!(
                            Errno::EINVAL,
                            "Cannot parse --private-users-ownership= value: {a}"
                        )
                    })?);
                *mask |= SettingsMask::USERNS;
            }
            "private-users-chown" => {
                args.userns_ownership = Some(UserNamespaceOwnership::Chown);
                *mask |= SettingsMask::USERNS;
            }
            "private-users-delegate" => {
                args.delegate_container_ranges = safe_atou(a).inspect_err(|e| {
                    log_error_errno_field!(
                        e,
                        "Failed to parse --private-users-delegate= parameter: {a}"
                    );
                })?;
                *mask |= SettingsMask::USERNS;
            }
            "U" => {
                if userns_supported() {
                    (userns_mode, args.uid_shift, args.uid_range) =
                        (None, UID_INVALID, DEFAULT_UID_RANGE);
                    *mask |= SettingsMask::USERNS;
                }
            }

            "private-network" => {
                args.private_network = true;
                *mask |= SettingsMask::NETWORK;
            }
            "network-interface" => {
                interface_pair_parse(&mut args.network_interfaces, a)?;
                args.private_network = true;
                *mask |= SettingsMask::NETWORK;
            }
            "network-macvlan" => {
                macvlan_pair_parse(&mut args.network_macvlan, a)?;
                args.private_network = true;
                *mask |= SettingsMask::NETWORK;
            }
            "network-ipvlan" => {
                ipvlan_pair_parse(&mut args.network_ipvlan, a)?;
                args.private_network = true;
                *mask |= SettingsMask::NETWORK;
            }
            "network-veth" => {
                args.network_veth = true;
                args.private_network = true;
                *mask |= SettingsMask::NETWORK;
            }
            "network-veth-extra" => {
                veth_extra_parse(&mut args.network_veth_extra, a).inspect_err(|e| {
                    log_error_errno_field!(
                        e,
                        "Failed to parse --network-veth-extra= parameter: {a}"
                    );
                })?;
                args.private_network = true;
                *mask |= SettingsMask::NETWORK;
            }
            "network-bridge" => {
                if !ifname_valid(a) {
                    invalid!("Bridge interface name not valid: {a}");
                }
                args.network_bridge = arg;
                args.network_veth = true;
                args.private_network = true;
                *mask |= SettingsMask::NETWORK;
            }
            "network-zone" => {
                let j = format!("vz-{a}");
                if !ifname_valid(&j) {
                    invalid!("Network zone name not valid: {j}");
                }
                args.network_zone = Some(j);
                args.network_veth = true;
                args.private_network = true;
                *mask |= SettingsMask::NETWORK;
            }
            "network-namespace-path" => {
                args.network_namespace_path = parse_path_argument(a, false)?;
                *mask |= SettingsMask::NETWORK;
            }
            "port" => {
                expose_port_parse(&mut args.expose_ports, a).map_err(|e| match e {
                    Errno::EEXIST => log_error_errno_field!(e, "Duplicate port specification: {a}"),
                    e => log_error_errno!(e, "Failed to parse host port {a}"),
                })?;
                *mask |= SettingsMask::EXPOSE_PORTS;
            }

            "capability" | "drop-capability" | "ambient-capability" => {
                let Some(m) = parse_capability_spec(a)? else {
                    return Ok(None);
                };
                match name {
                    "capability" => plus |= m,
                    "drop-capability" => minus |= m,
                    _ => args.caps_ambient |= m,
                }
                *mask |= SettingsMask::CAPABILITY;
            }
            "no-new-privileges" => {
                args.no_new_privileges = parse_boolean_argument("--no-new-privileges=", Some(a))?;
                *mask |= SettingsMask::NO_NEW_PRIVILEGES;
            }
            "system-call-filter" => {
                let (list, items) = match a.strip_prefix('~') {
                    Some(items) => (&mut args.syscall_deny_list, items),
                    None => (&mut args.syscall_allow_list, a),
                };
                let mut p = Some(items);
                while let Some(word) = extract_first_word(&mut p, None, ExtractFlags::empty())
                    .map_err(|e| log_error_errno!(e, "Failed to parse system call filter"))?
                {
                    list.push(word);
                }
                *mask |= SettingsMask::SYSCALL_FILTER;
            }
            "restrict-address-families" => {
                parse_address_families(
                    a,
                    args.restrict_address_families.get_or_insert_default(),
                    &mut args.restrict_address_families_is_allowlist,
                )
                .inspect_err(|e| {
                    log_error_errno_field!(
                        e,
                        "Failed to parse --restrict-address-families= argument: {a}"
                    );
                })?;
                *mask |= SettingsMask::RESTRICT_ADDRESS_FAMILIES;
            }
            "selinux-context" => args.selinux_context = arg,
            "selinux-apifs-context" => args.selinux_apifs_context = arg,

            "rlimit" => {
                if a == "help" {
                    puts((0..RLIMIT_MAX as u32).filter_map(rlimit_to_string));
                    return Ok(None);
                }
                let Some((name, value)) = a.split_once('=') else {
                    invalid!("--rlimit= expects an '=' assignment.");
                };
                let rl = rlimit_from_string_harder(name).ok_or_else(|| {
                    log_error_errno_field!(Errno::EINVAL, "Unknown resource limit: {name}")
                })?;
                args.rlimit[rl as usize] = Some(rlimit_parse(rl, value).inspect_err(|e| {
                    log_error_errno_field!(e, "Failed to parse resource limit: {value}");
                })?);
                *mask |= SettingsMask::rlimit(rl as usize);
            }
            "oom-score-adjust" => {
                args.oom_score_adjust = Some(parse_oom_score_adjust(a).inspect_err(|e| {
                    log_error_errno_field!(e, "Failed to parse --oom-score-adjust= parameter: {a}");
                })?);
                *mask |= SettingsMask::OOM_SCORE_ADJUST;
            }
            "cpu-affinity" => {
                args.cpu_set = parse_cpu_set(a)
                    .map_err(|e| log_error_errno!(e, "Failed to parse CPU affinity mask {a}"))?;
                *mask |= SettingsMask::CPU_AFFINITY;
            }
            "personality" => {
                args.personality = personality_from_string(a).ok_or_else(|| {
                    log_error_synthetic!(Errno::EINVAL, "Unknown or unsupported personality '{a}'.")
                })?;
                *mask |= SettingsMask::PERSONALITY;
            }

            "resolv-conf" => {
                if a == "help" {
                    puts(ResolvConfMode::ALL.iter().map(|m| m.as_str()));
                    return Ok(None);
                }
                args.resolv_conf = resolv_conf_mode_from_string(a).ok_or_else(|| {
                    log_error_errno_field!(
                        Errno::EINVAL,
                        "Failed to parse /etc/resolv.conf mode: {a}"
                    )
                })?;
                *mask |= SettingsMask::RESOLV_CONF;
            }
            "timezone" => {
                if a == "help" {
                    puts(TimezoneMode::ALL.iter().map(|m| m.as_str()));
                    return Ok(None);
                }
                args.timezone = timezone_mode_from_string(a).ok_or_else(|| {
                    log_error_errno_field!(
                        Errno::EINVAL,
                        "Failed to parse /etc/localtime mode: {a}"
                    )
                })?;
                *mask |= SettingsMask::TIMEZONE;
            }
            "link-journal" => {
                (args.link_journal, args.link_journal_try) =
                    parse_link_journal(a).inspect_err(|e| {
                        log_error_errno_field!(e, "Failed to parse link journal mode {a}");
                    })?;
                *mask |= SettingsMask::LINK_JOURNAL;
            }
            "j" => {
                (args.link_journal, args.link_journal_try) = (LinkJournal::Guest, true);
                *mask |= SettingsMask::LINK_JOURNAL;
            }
            "forward-journal" => args.forward_journal = parse_path_argument(a, false)?,
            "forward-journal-max-use"
            | "forward-journal-keep-free"
            | "forward-journal-max-file-size" => {
                let size = parse_size(a, 1024).map_err(|e| {
                    log_error_errno_field!(e, "Failed to parse --{name}= value: {a}")
                })?;
                *match name {
                    "forward-journal-max-use" => &mut args.forward_journal_max_use,
                    "forward-journal-keep-free" => &mut args.forward_journal_keep_free,
                    _ => &mut args.forward_journal_max_file_size,
                } = Some(size);
            }
            "forward-journal-max-files" => {
                args.forward_journal_max_files = Some(safe_atou64(a).inspect_err(|e| {
                    log_error_errno_field!(
                        e,
                        "Failed to parse --forward-journal-max-files= value: {a}"
                    );
                })?);
            }

            "bind" | "bind-ro" => {
                bind_mount_parse(&mut args.custom_mounts, a, name == "bind-ro").map_err(|e| {
                    log_error_errno!(e, "Failed to parse --bind(-ro)= argument {a}")
                })?;
                *mask |= SettingsMask::CUSTOM_MOUNTS;
            }
            "inaccessible" => {
                inaccessible_mount_parse(&mut args.custom_mounts, a).map_err(|e| {
                    log_error_errno!(e, "Failed to parse --inaccessible= argument {a}")
                })?;
                *mask |= SettingsMask::CUSTOM_MOUNTS;
            }
            "tmpfs" => {
                tmpfs_mount_parse(&mut args.custom_mounts, a)
                    .map_err(|e| log_error_errno!(e, "Failed to parse --tmpfs= argument {a}"))?;
                *mask |= SettingsMask::CUSTOM_MOUNTS;
            }
            "overlay" | "overlay-ro" => {
                overlay_mount_parse(&mut args.custom_mounts, a, name == "overlay-ro").map_err(
                    |e| match e {
                        Errno::EADDRNOTAVAIL => log_error_errno_field!(
                            e,
                            "--overlay(-ro)= needs at least two colon-separated directories specified."
                        ),
                        e => log_error_errno!(e, "Failed to parse --overlay(-ro)= argument {a}"),
                    },
                )?;
                *mask |= SettingsMask::CUSTOM_MOUNTS;
            }
            "bind-user" => {
                if !valid_user_group_name(a, ValidUserFlags::empty()) {
                    invalid!("Invalid user name to bind: {a}");
                }
                args.bind_user.push(a.to_string());
                *mask |= SettingsMask::BIND_USER;
            }
            "bind-user-shell" => {
                (args.bind_user_shell, args.bind_user_shell_copy) = match parse_user_shell(a)
                    .inspect_err(|e| {
                        log_error_errno_field!(e, "Invalid user shell to bind: {a}");
                    })? {
                    UserShell::Path(sh) => (Some(sh), false),
                    UserShell::Copy(copy) => (None, copy),
                };
                *mask |= SettingsMask::BIND_USER_SHELL;
            }
            "bind-user-group" => {
                if !valid_user_group_name(a, ValidUserFlags::empty()) {
                    invalid!("Invalid bind user auxiliary group name: {a}");
                }
                args.bind_user_groups.push(a.to_string());
            }

            "console" => {
                if a == "help" {
                    puts(ConsoleMode::ALL.iter().map(|m| m.as_str()));
                    return Ok(None);
                }
                args.console_mode = Some(ConsoleMode::from_string(a).ok_or_else(|| {
                    log_error_errno_field!(Errno::EINVAL, "Unknown console mode: {a}")
                })?);
                *mask |= SettingsMask::CONSOLE_MODE;
            }
            "pipe" => {
                args.console_mode = Some(ConsoleMode::Pipe);
                *mask |= SettingsMask::CONSOLE_MODE;
            }
            "background" => args.background = Some(parse_background_argument(a)?),

            "set-credential" => {
                machine_credential_set(&mut args.credentials, a)?;
                *mask |= SettingsMask::CREDENTIALS;
            }
            "load-credential" => {
                machine_credential_load(&mut args.credentials, a)?;
                *mask |= SettingsMask::CREDENTIALS;
            }

            "share-system" => {
                log_warning!(
                    "Please do not use --share-system anymore, use $SYSTEMD_NSPAWN_SHARE_* instead."
                );
                args.clone_ns_flags = 0;
            }
            "user" => {
                // This used to be what --uid= is now, with the argument required. So a following
                // argument that does not look like an option is a user as well.
                let user = match arg {
                    Some(user) => {
                        log_warning!("--user=NAME is deprecated, use --uid=NAME instead.");
                        Some(user)
                    }
                    None if opts.peek_next_arg().is_some_and(|t| !t.starts_with('-')) => {
                        log_warning!("--user NAME is deprecated, use --uid=NAME instead.");
                        opts.consume_next_arg()
                    }
                    None => None,
                };
                if user.is_some() {
                    args.user = user;
                    *mask |= SettingsMask::USER;
                } else {
                    runtime_scope = Some(RuntimeScope::User);
                }
            }
            "system" => runtime_scope = Some(RuntimeScope::System),
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser only gives names that are in OPTIONS"
            )]
            _ => unreachable!("the option {name} is not handled"),
        }
    }

    let parameters = opts.args();
    if !parameters.is_empty() {
        args.parameters = parameters;
        args.settings_mask |= SettingsMask::START_MODE;
    }

    // Not what was asked for literally, but it makes some sense, see
    // https://github.com/systemd/systemd/issues/3667.
    if args.ephemeral && args.template.is_some() && args.directory.is_none() {
        args.directory = args.template.take();
    }

    args.runtime_scope = runtime_scope.unwrap_or(if getuid().is_root() {
        RuntimeScope::System
    } else {
        RuntimeScope::User
    });

    args.userns_mode = userns_mode.unwrap_or(if args.runtime_scope == RuntimeScope::User {
        UserNamespaceMode::Managed
    } else if args.settings_mask.contains(SettingsMask::USERNS) {
        UserNamespaceMode::Pick
    } else {
        UserNamespaceMode::No
    });

    // Without privileges the kernel refuses to mount sysfs unless the network is private.
    if !args.settings_mask.contains(SettingsMask::NETWORK) {
        args.private_network = args.runtime_scope == RuntimeScope::User;
    }

    args.caps_retain |= plus;
    if args.private_network {
        args.caps_retain |= cap(CAP_NET_ADMIN);
    }
    args.caps_retain &= !minus;

    let forward_journal_limits = [
        args.forward_journal_max_use,
        args.forward_journal_keep_free,
        args.forward_journal_max_file_size,
        args.forward_journal_max_files,
    ];
    if forward_journal_limits.iter().any(Option::is_some) && args.forward_journal.is_none() {
        invalid!(
            "--forward-journal-max-use=/--forward-journal-keep-free=/--forward-journal-max-file-size=/\
             --forward-journal-max-files= require --forward-journal=."
        );
    }

    // Before the mask is changed below.
    parse_environment(&mut args)?;

    if mask_no_settings {
        args.settings_mask = SettingsMask::empty();
    }
    if mask_all_settings {
        args.settings_mask = SettingsMask::all();
    }

    Ok(Some(args))
}

/// `None` if the variable is not set.
fn getenv_bool_or_fail(name: &str) -> Result<Option<bool>> {
    match getenv_bool(name) {
        Ok(b) => Ok(Some(b)),
        Err(Errno::ENXIO) => Ok(None),
        Err(e) => Err(log_error_errno!(e, "Failed to parse ${name}")),
    }
}

fn parse_share_ns_env(args: &mut Args, name: &str, ns_flag: i32) -> Result {
    if let Some(share) = getenv_bool_or_fail(name)? {
        args.clone_ns_flags = (args.clone_ns_flags & !ns_flag) | if share { 0 } else { ns_flag };
        args.settings_mask |= SettingsMask::CLONE_NS_FLAGS;
    }
    Ok(())
}

fn parse_mount_settings_env(args: &mut Args) -> Result {
    if let Some(b) = getenv_bool_or_fail("SYSTEMD_NSPAWN_TMPFS_TMP")? {
        args.mount_settings
            .set(MountSettingsMask::APPLY_TMPFS_TMP, b);
    }

    match getenv("SYSTEMD_NSPAWN_API_VFS_WRITABLE").as_deref() {
        None => {}
        Some("network") => {
            args.mount_settings |=
                MountSettingsMask::APPLY_APIVFS_RO | MountSettingsMask::APPLY_APIVFS_NETNS;
        }
        Some(e) => {
            let writable = parse_boolean(e).map_err(|e| {
                log_error_errno!(e, "Failed to parse $SYSTEMD_NSPAWN_API_VFS_WRITABLE")
            })?;
            args.mount_settings
                .set(MountSettingsMask::APPLY_APIVFS_RO, !writable);
            args.mount_settings
                .remove(MountSettingsMask::APPLY_APIVFS_NETNS);
        }
    }
    Ok(())
}

fn parse_environment(args: &mut Args) -> Result {
    parse_share_ns_env(args, "SYSTEMD_NSPAWN_SHARE_NS_IPC", libc::CLONE_NEWIPC)?;
    parse_share_ns_env(args, "SYSTEMD_NSPAWN_SHARE_NS_PID", libc::CLONE_NEWPID)?;
    parse_share_ns_env(args, "SYSTEMD_NSPAWN_SHARE_NS_UTS", libc::CLONE_NEWUTS)?;
    parse_share_ns_env(args, "SYSTEMD_NSPAWN_SHARE_SYSTEM", CLONE_NS_FLAGS)?;

    parse_mount_settings_env(args)?;

    if !namespace_type_supported(NamespaceType::Cgroup) {
        args.use_cgns = false;
    } else if let Some(b) = getenv_bool_or_fail("SYSTEMD_NSPAWN_USE_CGNS")? {
        args.use_cgns = b;
        args.settings_mask |= SettingsMask::USE_CGNS;
    } else {
        args.use_cgns = true;
    }

    if let Some(e) = getenv("SYSTEMD_NSPAWN_CONTAINER_SERVICE") {
        args.container_service_name = e;
    }

    if let Some(e) = getenv("SYSTEMD_NSPAWN_NETWORK_MAC") {
        args.network_provided_mac = parse_ether_addr(&e).inspect_err(|e| {
            log_error_errno_field!(
                e,
                "Failed to parse provided MAC address via environment variable"
            );
        })?;
    }

    match getenv_bool("SYSTEMD_SUPPRESS_SYNC") {
        Ok(b) => args.suppress_sync = b,
        Err(Errno::ENXIO) => {}
        Err(e) => {
            log_debug_errno!(e, "Failed to parse $SYSTEMD_SUPPRESS_SYNC, ignoring");
        }
    }
    Ok(())
}

fn custom_mount_check_all(args: &Args) -> Result {
    for m in &args.custom_mounts {
        if path_equal(&m.destination, "/") && args.userns_mode != UserNamespaceMode::No {
            if let Some(ownership) = args
                .userns_ownership
                .filter(|o| *o != UserNamespaceOwnership::Off)
            {
                invalid!(
                    "--private-users-ownership={ownership} may not be combined with custom root mounts."
                );
            }
            if args.uid_shift == UID_INVALID {
                invalid!(
                    "--private-users with automatic UID shift may not be combined with custom root mounts."
                );
            }
        }
    }
    Ok(())
}

pub fn verify_arguments(args: &mut Args) -> Result {
    use MountSettingsMask as M;
    use UserNamespaceMode as U;
    use UserNamespaceOwnership as O;

    args.mount_settings
        .set(M::UNMANAGED, args.userns_mode != U::Managed);
    // selinuxfs can only be mounted with privileges and before entering the user namespace. In managed
    // mode that happens too early.
    args.mount_settings
        .set(M::PRIVILEGED, args.userns_mode != U::Managed);
    args.mount_settings
        .set(M::USE_USERNS, args.userns_mode != U::No);
    if args.private_network {
        args.mount_settings |= M::APPLY_APIVFS_NETNS;
    }

    if args.runtime_scope != RuntimeScope::System && args.userns_mode != U::Managed {
        invalid!(
            "User-scoped operation requires managed user namespaces, as otherwise no UID range can be acquired."
        );
    }
    if args.userns_mode == U::Managed && !args.private_network {
        invalid!(
            "Managed user namespace operation requires private networking, as otherwise /sys/ may not be mounted."
        );
    }
    if args.delegate_container_ranges > 0 && args.userns_mode != U::Managed {
        invalid!("--private-users-delegate= requires --private-users=managed.");
    }

    if args.clone_ns_flags & libc::CLONE_NEWPID == 0
        || args.clone_ns_flags & libc::CLONE_NEWUTS == 0
    {
        args.register = Some(false);
        if args.start_mode != StartMode::Pid1 {
            invalid!("--boot cannot be used without namespacing.");
        }
    }

    let ownership = *args.userns_ownership.get_or_insert(match args.userns_mode {
        U::Pick | U::Managed => O::Auto,
        U::No | U::Fixed => O::Off,
    });

    if args.start_mode == StartMode::Boot && args.kill_signal <= 0 {
        args.kill_signal = libc::SIGRTMIN() + 3;
    }

    // In volatile mode all file systems of the image are read-only.
    if args.volatile_mode != VolatileMode::No || has_custom_root_mount(&args.custom_mounts) {
        args.read_only = true;
    }

    if [&args.directory, &args.image, &args.mstack]
        .into_iter()
        .flatten()
        .count()
        > 1
    {
        invalid!("--directory=, --image= --mstack= may not be combined.");
    }
    if args.template.is_some() {
        if args.image.is_some() || args.mstack.is_some() {
            invalid!("--template= and --image=/--mstack= may not be combined.");
        }
        if args.directory.is_none() && args.machine.is_none() {
            invalid!("--template= needs --directory= or --machine=.");
        }
        if args.ephemeral {
            invalid!("--ephemeral and --template= may not be combined.");
        }
    }
    if args.ephemeral && args.mstack.is_some() {
        invalid!("--ephemeral and --mstack= may not be combined.");
    }

    // "try" means not to fail if it is not possible.
    if args.ephemeral
        && !matches!(args.link_journal, LinkJournal::No | LinkJournal::Auto)
        && !args.link_journal_try
    {
        invalid!("--ephemeral and --link-journal={{host,guest}} may not be combined.");
    }

    if args.userns_mode != U::No && !userns_supported() {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "--private-users= is not supported, kernel compiled without user namespace support."
        ));
    }
    if ownership == O::Chown && args.read_only {
        invalid!("--read-only and --private-users-ownership=chown may not be combined.");
    }
    // The read-only part cannot be changed, and an overlay would have to copy everything.
    if ownership == O::Chown && args.volatile_mode != VolatileMode::No {
        invalid!("--volatile= and --private-users-ownership=chown may not be combined.");
    }

    let network_pairs = [
        &args.network_interfaces,
        &args.network_macvlan,
        &args.network_ipvlan,
        &args.network_veth_extra,
    ];
    if args.network_namespace_path.is_some()
        && (network_pairs.iter().any(|l| !l.is_empty())
            || args.network_bridge.is_some()
            || args.network_zone.is_some()
            || args.network_veth)
    {
        invalid!("--network-namespace-path= cannot be combined with other network options.");
    }
    if args.network_bridge.is_some() && args.network_zone.is_some() {
        invalid!("--network-bridge= and --network-zone= may not be combined.");
    }
    if args.userns_mode != U::No
        && args.mount_settings.contains(M::APPLY_APIVFS_NETNS)
        && !args.private_network
    {
        invalid!(
            "Invalid namespacing settings. Mounting sysfs with --private-users requires --private-network."
        );
    }
    if args.userns_mode != U::No && !args.mount_settings.contains(M::APPLY_APIVFS_RO) {
        invalid!("Cannot combine --private-users with read-write API VFS mounts.");
    }
    if !args.expose_ports.is_empty() && !args.private_network {
        invalid!("Cannot use --port= without private networking.");
    }

    if args.caps_ambient != 0 {
        if args.caps_ambient == CAP_MASK_UNSET {
            invalid!("AmbientCapability= does not support the value all.");
        }
        if args.caps_ambient & args.caps_retain != args.caps_ambient {
            invalid!("AmbientCapability= setting is not fully covered by Capability= setting.");
        }
        if args.start_mode == StartMode::Boot {
            invalid!("AmbientCapability= setting is not useful for boot mode.");
        }
    }

    strv_uniq(&mut args.bind_user);
    strv_uniq(&mut args.bind_user_groups);
    if args.bind_user_shell.is_some() && args.bind_user.is_empty() {
        invalid!("Cannot use --bind-user-shell= without --bind-user=");
    }
    if !args.bind_user_groups.is_empty() && args.bind_user.is_empty() {
        invalid!("Cannot use --bind-user-group= without --bind-user=");
    }

    custom_mount_check_all(args)?;

    use std::os::fd::AsFd;
    if args.console_mode == Some(ConsoleMode::Pipe)
        && isatty_safe(std::io::stdin().as_fd())
        && isatty_safe(sd_basic::stdio::stdout().as_fd())
    {
        log_full!(
            if args.quiet { LOG_DEBUG } else { LOG_NOTICE },
            "Console mode 'pipe' selected, but standard input/output are connected to an interactive TTY. Most \
             likely you want to use 'interactive' console mode for proper interactivity and shell job control. \
             Proceeding anyway."
        );
    }

    Ok(())
}

/// The kernel exports each KEY=VALUE of its command line to process 1 as an environment variable if
/// KEY has no dot, with "_" for "-", instead of passing it as an argument. The same is done here, so
/// that such arguments behave as they do on a real boot.
pub fn split_boot_parameters(args: &mut Args) -> Result {
    if args.start_mode != StartMode::Boot {
        return Ok(());
    }

    let mut kept = Vec::new();
    for p in std::mem::take(&mut args.parameters) {
        if let Ok((key, value)) = split_pair(&p, "=")
            && !key.contains('.')
        {
            let key = key.replace('-', "_");
            if env_name_is_valid(&key) && env_value_is_valid(value) {
                strv_env_assign(&mut args.setenv, &key, Some(value))
                    .map_err(|e| log_error_errno!(e, "Cannot assign environment variable"))?;
                args.settings_mask |= SettingsMask::ENVIRONMENT;
                continue;
            }
        }
        kept.push(p);
    }
    args.parameters = kept;
    Ok(())
}

pub fn verify_network_interfaces_initialized(args: &Args) -> Result {
    [
        &args.network_interfaces,
        &args.network_macvlan,
        &args.network_ipvlan,
    ]
    .into_iter()
    .try_for_each(|l| test_network_interfaces_initialized(l))
}
