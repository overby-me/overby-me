//! storagectl, and as `mount.storage` a helper of mount(8): `src/storage/storagectl.c`

sd_basic::link_shared_library!();

use std::ffi::{CString, OsString};
use std::os::fd::AsFd;
use std::process::ExitCode;

use nix::fcntl::{OFlag, open};
use nix::sys::socket::{AddressFamily, SockFlag, SockType, socket};
use nix::sys::stat::{Mode, fstat};
use sd_basic::ansi_color::{ansi_highlight_green, ansi_highlight_green_red, ansi_highlight_red};
use sd_basic::errno::errno_to_name;
use sd_basic::escape::{ShellEscapeFlags, quote_command_line};
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fd_util::{fd_cloexec, format_proc_fd_path};
use sd_basic::missing_syscall::{MOUNT_ATTR_IDMAP, MountAttr};
use sd_basic::mount_util::open_tree_attr_with_fallback;
use sd_basic::namespace_util::userns_acquire;
use sd_basic::parse_util::parse_size;
use sd_basic::path_lookup::runtime_directory_generic;
use sd_basic::path_util::path_extract_filename;
use sd_basic::polkit_agent::polkit_agent_open_if_enabled;
use sd_basic::recurse_dir::{RecurseDirFlags, readdir_all};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::socket_util::connect_unix_path;
use sd_basic::stat_util::{stat_verify_directory, stat_verify_regular_or_block};
use sd_basic::string_util::strextend_with_separator;
use sd_basic::user_util::{USERNS_RANGE_SIZE, gid_is_valid, uid_is_valid};
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_error_errno_field, log_warning};
use sd_machine_shared::machine_util::{BindVolume, ReadOnlyMode};
use sd_machine_shared::storage_util::{
    CreateMode, StorageAcquireReply, StorageError, VolumeType, storage_acquire_volume,
    storage_provider_name_is_valid, storage_template_name_is_valid, storage_volume_name_is_valid,
};
use sd_shared::format_table::{Cell, CellData, Table, TableErsatz};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{
    HELP, INTROSPECT_CLI, JSON, NO_ASK_PASSWORD, NO_LEGEND, NO_PAGER, Opt, SYSTEM, USER, VERSION,
    option_namespace, option_short,
};
use sd_shared::pager::PagerFlags;
use sd_shared::parse_argument::{parse_json_argument, parse_path_argument};
use sd_shared::verbs::{
    Cli, CommandDescription, VERB_ANY, VerbFlags, command, invoked_as, verb, verb_noarg,
};
use sd_varlink::json::{
    self, Builder, DispatchField, DispatchFlags, FormatFlags, Value, VariantType,
};
use sd_varlink::varlink_util::varlink_execute_directory;
use sd_varlink::{Reply, dispatch_table};

#[macro_use(println)]
extern crate sd_basic;

const NAMESPACE_CTL: &str = "storagectl";
const NAMESPACE_MOUNT: &str = "mount.storage";

const OPTIONS: &[Opt] = &[
    option_namespace(NAMESPACE_CTL),
    HELP,
    VERSION,
    NO_PAGER,
    NO_LEGEND,
    JSON,
    NO_ASK_PASSWORD,
    SYSTEM,
    USER,
    INTROSPECT_CLI,
    option_namespace(NAMESPACE_MOUNT),
    option_short("f", "", ""),
    option_short("o", "OPTIONS", ""),
    option_short("t", "FSTYPE", ""),
    // Sloppy mount options, no mtab, and verbose
    option_short("s", "", ""),
    option_short("n", "", ""),
    option_short("v", "", ""),
    // A namespace to mount in
    option_short("N", "NS", ""),
];

static CLI: Cli<Args> = Cli {
    items: &[
        command(CommandDescription {
            names: &["storagectl"],
            abstract_: "Enumerate storage volumes and providers.",
            man_pages: &["storagectl(1)"],
            option_namespace: Some(NAMESPACE_CTL),
            ..CommandDescription::EMPTY
        }),
        verb(
            verb_help,
            "help",
            &[],
            VERB_ANY,
            VERB_ANY,
            VerbFlags::empty(),
            "",
        ),
        verb(
            verb_list_volumes,
            "volumes",
            &["GLOB"],
            VERB_ANY,
            2,
            VerbFlags::DEFAULT,
            "List storage volumes",
        ),
        verb(
            verb_templates,
            "templates",
            &["GLOB"],
            VERB_ANY,
            2,
            VerbFlags::empty(),
            "List storage volume templates",
        ),
        verb_noarg(verb_providers, "providers", "List storage providers"),
        command(CommandDescription {
            names: &["mount.storage"],
            abstract_: "External helper for mount.8 to expose storage volumes.",
            man_pages: &["storagectl(1)"],
            option_namespace: Some(NAMESPACE_MOUNT),
            ..CommandDescription::EMPTY
        }),
    ],
    options: OPTIONS,
};

struct Args {
    json_format_flags: FormatFlags,
    pager_flags: PagerFlags,
    legend: bool,
    ask_password: bool,
    runtime_scope: RuntimeScope,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            json_format_flags: FormatFlags::OFF,
            pager_flags: PagerFlags::empty(),
            legend: true,
            ask_password: true,
            runtime_scope: RuntimeScope::System,
        }
    }
}

fn verb_help(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    CLI.command_print_help(Some(args.pager_flags))
}

/// Where the sockets of the providers are.
fn socket_directory(args: &Args) -> Result<String> {
    runtime_directory_generic(args.runtime_scope, "systemd/io.systemd.StorageProvider")
        .map_err(|e| log_error_errno!(e, "Failed to determine socket directory"))
}

/// Asks all providers for their volumes or templates, and adds a row per reply. An error is one of the provider, which
/// may have none.
fn list(
    args: &Args,
    method: &str,
    what: &str,
    glob: Option<&String>,
    mut add_row: impl FnMut(String, &Value) -> Result,
) -> Result {
    let socket_path = socket_directory(args)?;
    let parameters = Builder::new().non_null("matchName", glob.cloned()).build();
    let on_reply = |d: &str, reply: Reply| {
        if let Some(error_id) = &reply.error_id {
            log_debug!("{d}: Received error '{error_id}', ignoring.");
            return Ok(());
        }
        let provider = path_extract_filename(d)
            .map_err(|e| log_error_errno!(e, "Failed to extract provider name from socket path"))?;
        add_row(provider, &reply.parameters)
    };
    match varlink_execute_directory(&socket_path, method, &parameters, true, 0, on_reply) {
        Ok(_) | Err(Errno::ENOENT) => Ok(()),
        Err(e) => Err(log_error_errno!(e, "Failed to enumerate {what}")),
    }
}

/// `none` is the message for an empty table, `what` is said about the number of rows.
fn print_table(args: &Args, mut t: Table, none: &str, what: &str) -> Result<i32> {
    if !t.is_empty() {
        t.print_with_pager(args.json_format_flags, args.pager_flags, args.legend)?;
    }
    if args.legend && args.json_format_flags.contains(FormatFlags::OFF) {
        if t.is_empty() {
            println!("{none}");
        } else {
            println!("\n{} {what} listed.", t.rows() - 1);
        }
    }
    Ok(0)
}

fn new_table(headers: &[&str], sort: &[usize]) -> Table {
    let mut t = Table::new(headers);
    t.set_sort(sort);
    t.set_ersatz_string(TableErsatz::Dash);
    t
}

#[derive(Default)]
struct VolumeReply {
    name: Option<String>,
    type_: Option<String>,
    read_only: Option<bool>,
    size_bytes: Option<u64>,
    used_bytes: Option<u64>,
}

fn verb_list_volumes(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    const TABLE: &[DispatchField<VolumeReply>] = dispatch_table! { VolumeReply;
        "name", VariantType::String, json::dispatch_string, name, 0;
        "type", VariantType::String, json::dispatch_string, type_, 0;
        "readOnly", VariantType::Boolean, json::dispatch_tristate, read_only, 0;
        "sizeBytes", _, json::dispatch_optional(json::dispatch_uint64), size_bytes, 0;
        "usedBytes", _, json::dispatch_optional(json::dispatch_uint64), used_bytes, 0;
    };
    let mut t = new_table(&["provider", "name", "type", "ro", "size", "used"], &[0, 1]);
    list(
        args,
        "io.systemd.StorageProvider.ListVolumes",
        "storage volumes",
        argv.get(1),
        |provider, parameters| {
            let mut p = VolumeReply::default();
            json::dispatch(parameters, TABLE, DispatchFlags::ALLOW_EXTENSIONS, &mut p)
                .map_err(|e| log_error_errno!(e.errno, "Failed to decode List() reply"))?;
            t.add(Cell::string(provider));
            t.add(Cell::opt_string(p.name));
            t.add(Cell::opt_string(p.type_));
            let ro = Cell::new(CellData::Tristate(p.read_only));
            t.add(match p.read_only {
                Some(true) => ro.color(ansi_highlight_red()),
                Some(false) => ro.color(ansi_highlight_green()),
                None => ro,
            });
            for bytes in [p.size_bytes, p.used_bytes] {
                let cell = bytes.map_or(CellData::Empty, CellData::Size);
                t.add(Cell::new(cell).align_percent(100));
            }
            Ok(())
        },
    )?;
    print_table(args, t, "No storage volumes.", "storage volumes")
}

#[derive(Default)]
struct TemplateReply {
    name: Option<String>,
    type_: Option<String>,
}

fn verb_templates(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    const TABLE: &[DispatchField<TemplateReply>] = dispatch_table! { TemplateReply;
        "name", VariantType::String, json::dispatch_string, name, 0;
        "type", VariantType::String, json::dispatch_string, type_, 0;
    };
    let mut t = new_table(&["provider", "name", "type"], &[0, 1]);
    list(
        args,
        "io.systemd.StorageProvider.ListTemplates",
        "storage volume templates",
        argv.get(1),
        |provider, parameters| {
            let mut p = TemplateReply::default();
            json::dispatch(parameters, TABLE, DispatchFlags::ALLOW_EXTENSIONS, &mut p)
                .map_err(|e| log_error_errno!(e.errno, "Failed to decode ListTemplates() reply"))?;
            t.add(Cell::string(provider));
            t.add(Cell::opt_string(p.name));
            t.add(Cell::opt_string(p.type_));
            Ok(())
        },
    )?;
    print_table(args, t, "No templates.", "templates")
}

fn verb_providers(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let socket_path = socket_directory(args)?;
    let mut t = new_table(&["provider", "listening"], &[0]);
    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY;
    match open(socket_path.as_str(), flags, Mode::empty()) {
        Err(Errno::ENOENT) => {}
        Err(e) => return Err(log_error_errno!(e, "Failed to open '{socket_path}'")),
        Ok(fd) => {
            let flags = RecurseDirFlags::SORT
                | RecurseDirFlags::IGNORE_DOT
                | RecurseDirFlags::MUST_BE_SOCKET;
            let dentries = readdir_all(fd.as_fd(), flags)
                .map_err(|e| log_error_errno!(e, "Failed to enumerate '{socket_path}'"))?;
            for name in dentries.iter().filter_map(|de| de.name()) {
                if !storage_provider_name_is_valid(name) {
                    continue;
                }
                let socket_fd = socket(
                    AddressFamily::Unix,
                    SockType::Stream,
                    SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
                    None,
                )
                .map_err(|e| {
                    log_error_errno!(e, "Failed to allocate AF_UNIX/SOCK_STREAM socket")
                })?;
                let r = connect_unix_path(socket_fd.as_fd(), fd.as_fd(), name);
                let listening = match r {
                    Ok(()) => "yes".to_owned(),
                    Err(e) => format!("no ({})", errno_to_name(e as i32).unwrap_or("(null)")),
                };
                t.add(Cell::string(name));
                t.add(Cell::string(listening).color(ansi_highlight_green_red(r.is_ok())));
            }
        }
    }
    print_table(args, t, "No providers.", "providers")
}

/// The arguments that are left, `None` if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>, args: &mut Args) -> Result<Option<Vec<String>>> {
    let mut opts = CLI.option_parser(argv).namespace(NAMESPACE_CTL);
    while let Some(option) = opts.option_parse()? {
        match option {
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "no-legend" => args.legend = false,
            "json" => match parse_json_argument(opts.arg())? {
                Some(flags) => args.json_format_flags = flags,
                None => return Ok(None),
            },
            "no-ask-password" => args.ask_password = false,
            "system" => args.runtime_scope = RuntimeScope::System,
            "user" => args.runtime_scope = RuntimeScope::User,
            "help" => {
                CLI.command_print_help(Some(args.pager_flags))?;
                return Ok(None);
            }
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            _ => {
                CLI.introspect_cli(args.json_format_flags)?;
                return Ok(None);
            }
        }
    }
    Ok(Some(opts.args()))
}

/// What there is about storage among the options of a mount. The rest is for mount(8).
#[derive(Default)]
struct MountOptions {
    filtered: String,
    template: Option<String>,
    create_mode: Option<CreateMode>,
    create_size: Option<u64>,
    read_only: Option<ReadOnlyMode>,
}

fn parse_mount_options(mut options: Option<&str>) -> Result<MountOptions> {
    let mut m = MountOptions::default();
    let flags = ExtractFlags::KEEP_QUOTE | ExtractFlags::UNESCAPE_SEPARATORS;
    while let Some(word) = extract_first_word(&mut options, Some(","), flags)
        .map_err(|e| log_error_errno!(e, "Failed to extract mount option"))?
    {
        let Some(t) = word.strip_prefix("storage.") else {
            match word.as_str() {
                "ro" => m.read_only = Some(ReadOnlyMode::Yes),
                "rw" => m.read_only = Some(ReadOnlyMode::No),
                _ => strextend_with_separator(&mut m.filtered, ",", &word),
            }
            continue;
        };
        if let Some(v) = t.strip_prefix("create=") {
            m.create_mode = Some(CreateMode::from_string(v).ok_or_else(|| {
                log_error_errno_field!(
                    Errno::EINVAL,
                    "Failed to parse storage.create= parameter: {v}"
                )
            })?);
        } else if let Some(v) = t.strip_prefix("create-size=") {
            m.create_size = Some(parse_size(v, 1024).map_err(|e| {
                log_error_errno_field!(e, "Failed to parse storage.create-size= parameter: {v}")
            })?);
        } else if let Some(v) = t.strip_prefix("template=") {
            if !storage_template_name_is_valid(v) {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Invalid template name, refusing: {v}"
                ));
            }
            m.template = Some(v.to_owned());
        } else {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Unknown mount option '{word}', refusing."
            ));
        }
    }
    Ok(m)
}

/// Says in words what the provider replied.
fn log_acquire_error(error: &StorageError, bv: &BindVolume) -> Errno {
    let (e, id) = error;
    let name = &bv.volume;
    let type_ = bv.request_as.map_or("(null)", VolumeType::as_str);
    let short = id
        .as_deref()
        .and_then(|id| id.strip_prefix("io.systemd.StorageProvider."));
    match short {
        Some("NoSuchVolume") => {
            log_error_synthetic!(Errno::ENOENT, "Volume '{name}' not known.")
        }
        Some("NoSuchTemplate") => log_error_synthetic!(
            Errno::ENOENT,
            "Template '{}' not known.",
            bv.template.as_deref().unwrap_or("(null)")
        ),
        Some("VolumeExists") => {
            log_error_synthetic!(Errno::EEXIST, "Volume '{name}' exists already.")
        }
        Some("TypeNotSupported") => log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "Storage provider does not support the specified volume type '{type_}'."
        ),
        Some("WrongType") => log_error_synthetic!(
            Errno::EADDRNOTAVAIL,
            "Volume '{name}' is not of type '{type_}'."
        ),
        Some("CreateNotSupported") => log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "Storage provider does not support creating volumes."
        ),
        Some("CreateSizeRequired") => log_error_synthetic!(
            Errno::ENODATA,
            "Storage provider requires a create size to be provided when creating volumes on-the-fly. Use 'storage.create-size=' mount option."
        ),
        Some("ReadOnlyVolume") => {
            log_error_synthetic!(Errno::EROFS, "Volume '{name}' is read-only.")
        }
        Some("BadTemplate") => log_error_synthetic!(
            Errno::EADDRNOTAVAIL,
            "Template does not apply to this volume type."
        ),
        _ => match id {
            Some(id) => log_error_errno!(
                e,
                "Failed to issue io.systemd.StorageProvider.Acquire() varlink call ({id})"
            ),
            None => log_error_errno!(
                e,
                "Failed to issue io.systemd.StorageProvider.Acquire() varlink call"
            ),
        },
    }
}

/// With a file system to mount either type that can have one will do.
fn acquire_volume(args: &Args, mut bv: BindVolume) -> Result<StorageAcquireReply> {
    let acquire =
        |bv: &BindVolume| storage_acquire_volume(args.runtime_scope, bv, args.ask_password);
    let error = match acquire(&bv) {
        Ok(reply) => return Ok(reply),
        Err(error) => error,
    };
    let wrong_type = matches!(
        error.1.as_deref(),
        Some(
            "io.systemd.StorageProvider.TypeNotSupported" | "io.systemd.StorageProvider.WrongType"
        )
    );
    if bv.request_as == Some(VolumeType::Reg) && wrong_type {
        bv.request_as = Some(VolumeType::Blk);
        if let Ok(reply) = acquire(&bv) {
            return Ok(reply);
        }
        bv.request_as = Some(VolumeType::Reg);
    }
    Err(log_acquire_error(&error, &bv))
}

/// Checks that the directory belongs to the foreign users that the provider says, and maps them to ours.
fn remap_directory(reply: &mut StorageAcquireReply) -> Result {
    let invalid = |message: &str| log_error_synthetic!(Errno::EINVAL, "{message}");
    if reply.type_ != VolumeType::Dir {
        return Err(invalid(
            "Mount as directory requested, but volume is not a directory.",
        ));
    }
    if !uid_is_valid(reply.base_uid) || !gid_is_valid(reply.base_gid) {
        return Err(invalid(
            "Provider did not report base UID/GID, cannot mount.",
        ));
    }
    let (Some(end_uid), Some(end_gid)) = (
        reply.base_uid.checked_add(USERNS_RANGE_SIZE),
        reply.base_gid.checked_add(USERNS_RANGE_SIZE),
    ) else {
        return Err(invalid("Returned base UID/GID out of range."));
    };
    let st = fstat(&reply.fd)
        .map_err(|e| log_error_errno!(e, "Failed to stat returned file descriptor"))?;
    stat_verify_directory(&st).map_err(|e| {
        log_error_errno!(
            e,
            "File descriptor for directory volume is not a directory inode"
        )
    })?;
    if !(reply.base_uid..end_uid).contains(&st.st_uid)
        || !(reply.base_gid..end_gid).contains(&st.st_gid)
    {
        return Err(log_error_synthetic!(
            Errno::EPERM,
            "File descriptor for directory volume is not owned by base UID/GID range, refusing."
        ));
    }

    let line = |base| format!("{base} 0 {USERNS_RANGE_SIZE}\n");
    let userns_fd = userns_acquire(&line(reply.base_uid), &line(reply.base_gid), true)
        .map_err(|e| log_error_errno!(e, "Failed to acquire new user namespace"))?;
    let attr = MountAttr {
        attr_set: MOUNT_ATTR_IDMAP,
        attr_clr: 0,
        propagation: 0,
        userns_fd: std::os::fd::AsRawFd::as_raw_fd(&userns_fd) as u64,
    };
    let flags = libc::OPEN_TREE_CLONE | libc::OPEN_TREE_CLOEXEC;
    reply.fd = open_tree_attr_with_fallback(reply.fd.as_fd(), "", flags, &attr)
        .map_err(|e| log_error_errno!(e, "Failed to set ID mapping on returned mount"))?;
    Ok(())
}

/// What mount(8) calls for the types "storage" (directories) and "storage.TYPE" (a file system of that type):
///
///     mount -t storage fs:mydirvolume /some/place
///     mount -t storage.ext4 fs:myblkvolume /some/place
fn run_as_mount_helper(argv: Vec<OsString>, args: &Args) -> Result<i32> {
    let (mut fstype, mut options, mut fake) = (None, None, false);
    let mut opts = CLI.option_parser(argv).namespace(NAMESPACE_MOUNT);
    while let Some(option) = opts.option_parse()? {
        match option {
            "f" => fake = true,
            "o" => options = Some(opts.arg().to_owned()),
            "t" => {
                fstype = opts.arg().strip_prefix("storage.").map(str::to_owned);
                match &fstype {
                    Some(t) if t.starts_with("storage.") || t == "storage" => {
                        return Err(log_error_synthetic!(
                            Errno::EINVAL,
                            "Refusing nested storage volumes."
                        ));
                    }
                    None if opts.arg() != "storage" => {
                        log_warning!("Unexpected file system type '{}', ignoring.", opts.arg());
                    }
                    _ => {}
                }
            }
            "N" => {
                return Err(log_error_synthetic!(
                    Errno::EOPNOTSUPP,
                    "Option -{option} is not implemented, refusing."
                ));
            }
            _ => log_debug!("Ignoring option -{option}, not implemented."),
        }
    }
    let positional = opts.args();
    let [volume, path] = positional.as_slice() else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Expected a storage volume specification and target directory as only arguments."
        ));
    };
    let Some((provider, name)) = volume.split_once(':') else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Invalid storage volume specification, refusing: {volume}"
        ));
    };
    if !storage_provider_name_is_valid(provider) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Invalid storage provider name: {provider}"
        ));
    }
    if !storage_volume_name_is_valid(name) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Invalid storage volume name: {name}"
        ));
    }
    let path = parse_path_argument(path, false)?;
    let mut mount_options = parse_mount_options(options.as_deref())?;
    if fake {
        return Ok(0);
    }

    let _ = polkit_agent_open_if_enabled(true, args.ask_password);

    let mut reply = acquire_volume(
        args,
        BindVolume {
            provider: provider.to_owned(),
            volume: name.to_owned(),
            config: None,
            template: mount_options.template,
            create_mode: mount_options.create_mode,
            read_only: mount_options.read_only,
            create_size_bytes: mount_options.create_size.unwrap_or(u64::MAX),
            request_as: Some(if fstype.is_some() {
                VolumeType::Reg
            } else {
                VolumeType::Dir
            }),
        },
    )?;

    let mut cmdline = vec!["mount".to_owned(), "-c".to_owned()];
    if let Some(fstype) = fstype {
        if !matches!(reply.type_, VolumeType::Reg | VolumeType::Blk) {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Mounting as file system type '{fstype}' requested, but volume is not a block device or regular file."
            ));
        }
        let st = fstat(&reply.fd)
            .map_err(|e| log_error_errno!(e, "Failed to stat returned file descriptor"))?;
        stat_verify_regular_or_block(&st).map_err(|e| {
            log_error_errno!(
                e,
                "File descriptor for block/regular volume is not a block or regular inode"
            )
        })?;
        cmdline.extend(["-t".to_owned(), fstype]);
    } else {
        remap_directory(&mut reply)?;
        cmdline.push("--bind".to_owned());
    }

    let read_only =
        reply.read_only == Some(true) || mount_options.read_only == Some(ReadOnlyMode::Yes);
    let mode = if read_only { "ro" } else { "rw" };
    strextend_with_separator(&mut mount_options.filtered, ",", mode);
    cmdline.extend(["-o".to_owned(), mount_options.filtered]);
    cmdline.push(format_proc_fd_path(reply.fd.as_fd()));
    cmdline.extend(path);

    fd_cloexec(reply.fd.as_fd(), false)
        .map_err(|e| log_error_errno!(e, "Failed to disable O_CLOEXEC for mount fd"))?;
    log_debug!(
        "Chain-loading: {}",
        quote_command_line(&cmdline, ShellEscapeFlags::EMPTY)
    );

    // Not by $PATH: mount(8) may have called us setuid, when others must not say what runs.
    let failed = |e| log_error_errno!(e, "Failed to execute mount tool");
    let cmdline = cmdline
        .into_iter()
        .map(|a| CString::new(a).map_err(|_e| Errno::EINVAL))
        .collect::<Result<Vec<_>>>()
        .map_err(failed)?;
    match nix::unistd::execv(c"/bin/mount", &cmdline) {
        Ok(never) => match never {},
        Err(e) => Err(failed(e)),
    }
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let mut args = Args::default();
    if invoked_as().contains("mount.storage") {
        return run_as_mount_helper(argv, &args);
    }
    match parse_argv(argv, &mut args)? {
        Some(rest) => CLI.dispatch_verb(&rest, &mut args),
        None => Ok(0),
    }
}

fn main() -> ExitCode {
    main_function(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mount_options() {
        let m = parse_mount_options(Some(
            "noatime,storage.create=any,ro,storage.create-size=1M,storage.template=directory,x",
        ))
        .unwrap();
        assert_eq!(m.filtered, "noatime,x");
        assert_eq!(m.create_mode, Some(CreateMode::Any));
        assert_eq!(m.create_size, Some(1 << 20));
        assert_eq!(m.template.as_deref(), Some("directory"));
        assert_eq!(m.read_only, Some(ReadOnlyMode::Yes));
        for wrong in [
            "storage.create=x",
            "storage.create-size=x",
            "storage.template=a\nb",
            "storage.foo",
        ] {
            assert_eq!(parse_mount_options(Some(wrong)).err(), Some(Errno::EINVAL));
        }
    }
}
