//! systemd-tmpfiles: `src/tmpfiles/tmpfiles.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libselinux.so.1";
    suggested: "libcrypto.so.4", "libcryptsetup.so.12";
}

mod apply;
mod clean;
mod item;
mod offline_passwd;
mod parse_line;

use std::cell::OnceCell;
use std::collections::HashSet;
use std::ffi::OsString;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::process::ExitCode;

use indexmap::IndexMap;
use nix::fcntl::{AT_FDCWD, AtFlags, OFlag, openat};
use nix::sys::stat::{Mode, fstat, umask};
use nix::unistd::UnlinkatFlags;
use sd_basic::capability_util::have_effective_cap;
use sd_basic::chase::{ChaseFlags, chase, stat_unsafe_transition};
use sd_basic::conf_files::{conf_file_read, conf_files_list_with_replacement};
use sd_basic::constants::conf_paths;
use sd_basic::creds_util::get_credentials_dir;
use sd_basic::errno::errno_is_resource;
use sd_basic::fd_util::fd_get_path;
use sd_basic::glob_util::{fnmatch, glob_non_glob_prefix, string_is_glob};
use sd_basic::image_policy::{ImagePolicy, parse_image_policy_argument};
use sd_basic::label_util::{mac_init, mac_label_context_new};
use sd_basic::log::{LOG_DEBUG, LOG_ERR, log_enabled};
use sd_basic::mkdir::{mkdirat_label, mkdirat_parents_label};
use sd_basic::mountpoint_util::is_mount_point_at;
use sd_basic::path_lookup::{user_search_dirs, xdg_user_runtime_dir};
use sd_basic::path_util::{
    filename_is_valid, is_path, path_equal, path_is_absolute, path_join, path_prefixes,
    path_startswith, path_strv_make_absolute_cwd,
};
use sd_basic::rlimit_util::rlimit_nofile_bump;
use sd_basic::rm_rf::{RemoveFlags, fstatat_harder, rm_rf_children, unlinkat_harder};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::selinux_util::LabelContext;
use sd_basic::stat_util::{FileStat, proc_mounted};
use sd_basic::umask_util::UmaskGuard;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_full_errno, log_notice,
    log_notice_errno_field, log_warning_errno,
};
use sd_dissect::dissect_image::{DissectImageFlags, mount_image_privately_interactively};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function_with_positive_failure};
use sd_shared::options::{
    CAT_CONFIG, HELP, INTROSPECT_CLI, NO_PAGER, Opt, TLDR, VERSION, option, option_group,
    option_long, option_short,
};
use sd_shared::pager::{PagerFlags, pager_open};
use sd_shared::parse_argument::parse_path_argument;
use sd_shared::pretty_print::{CatFlags, cat_files};
use sd_shared::verbs::{Cli, CommandDescription, Item as CliItem, command, should_bypass};
use sd_varlink::json::FormatFlags;

use apply::*;
use item::{Item, ItemType, OperationMask};
use parse_line::{errno_is_noinfo, parse_line};

const EX_DATAERR: i32 = 65;
const EX_CANTCREAT: i32 = 73;
const HIGH_RLIMIT_NOFILE: u32 = 512 * 1024;
const CAP_MKNOD: u32 = 27;

pub struct Args {
    cat_flags: CatFlags,
    dry_run: bool,
    inline: bool,
    runtime_scope: RuntimeScope,
    operation: OperationMask,
    boot: bool,
    graceful: bool,
    pager_flags: PagerFlags,
    include_prefixes: Vec<String>,
    exclude_prefixes: Vec<String>,
    root: Option<String>,
    image: Option<String>,
    replace: Option<String>,
    image_policy: Option<ImagePolicy>,
    /// Configuration files, or lines with --inline.
    config: Vec<String>,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            cat_flags: CatFlags::CONFIG_OFF,
            dry_run: false,
            inline: false,
            runtime_scope: RuntimeScope::System,
            operation: OperationMask::empty(),
            boot: false,
            graceful: false,
            pager_flags: PagerFlags::empty(),
            include_prefixes: Vec::new(),
            exclude_prefixes: Vec::new(),
            root: None,
            image: None,
            replace: None,
            image_policy: None,
            config: Vec::new(),
        }
    }
}

/// All lines for a path, and where it is in the tree of such paths. The references are indices.
#[derive(Default)]
pub struct ItemArray {
    items: Vec<Item>,
    parent: Option<usize>,
    children: Vec<usize>,
}

pub struct Context {
    args: Args,
    /// For the labels of files below `--root=`.
    label_context: Option<LabelContext>,
    arrays: Vec<ItemArray>,
    /// By path, in the order of the configuration.
    items: IndexMap<String, usize>,
    /// The types that take a pattern.
    globs: IndexMap<String, usize>,
    unix_sockets: OnceCell<Option<HashSet<String>>>,
    uid_cache: offline_passwd::Cache,
    gid_cache: offline_passwd::Cache,
}

impl Context {
    fn new(args: Args) -> Self {
        Self {
            args,
            label_context: None,
            arrays: Vec::new(),
            items: IndexMap::new(),
            globs: IndexMap::new(),
            unix_sockets: OnceCell::new(),
            uid_cache: OnceCell::new(),
            gid_cache: OnceCell::new(),
        }
    }
}

const ITEMS: &[CliItem<()>] = &[command(CommandDescription {
    names: &["systemd-tmpfiles"],
    abstract_: "Create, delete, and clean up files and directories.",
    argspec: &["[CONFIGURATION FILE…]"],
    man_pages: &["systemd-tmpfiles(8)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    option_group("Commands"),
    option_long("create", "", "Create and adjust files and directories"),
    option_long("clean", "", "Clean up files and directories"),
    option_long(
        "remove",
        "",
        "Remove files and directories marked for removal",
    ),
    option_long(
        "purge",
        "",
        "Delete files and directories marked for creation in specified configuration files (careful!)",
    ),
    CAT_CONFIG,
    TLDR,
    HELP,
    VERSION,
    option_group("Options"),
    option_long("user", "", "Execute user configuration"),
    option_long("boot", "", "Execute actions only safe at boot"),
    option_long("graceful", "", "Quietly ignore unknown users or groups"),
    option_long(
        "prefix",
        "PATH",
        "Only apply rules with the specified prefix",
    ),
    option_long(
        "exclude-prefix",
        "PATH",
        "Ignore rules with the specified prefix",
    ),
    option_short(
        "E",
        "",
        "Ignore rules prefixed with /dev, /proc, /run, /sys",
    ),
    option_long("root", "PATH", "Operate on an alternate filesystem root"),
    option_long("image", "PATH", "Operate on disk image as filesystem root"),
    option_long(
        "image-policy",
        "POLICY",
        "Specify disk image dissection policy",
    ),
    option_long("replace", "PATH", "Treat arguments as replacement for PATH"),
    option("n", "dry-run", "", "Just print what would be done"),
    option_long("inline", "", "Treat arguments as configuration lines"),
    NO_PAGER,
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// File systems that are not on disk, and which something is probably mounted over.
fn exclude_default_prefixes(args: &mut Args) {
    for prefix in ["/dev", "/proc", "/run", "/sys"] {
        if !args.exclude_prefixes.iter().any(|p| p == prefix) {
            args.exclude_prefixes.push(prefix.into());
        }
    }
}

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut args = Args::default();
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "create" => args.operation |= OperationMask::CREATE,
            "clean" => args.operation |= OperationMask::CLEAN,
            "remove" => args.operation |= OperationMask::REMOVE,
            "purge" => args.operation |= OperationMask::PURGE,
            "cat-config" => args.cat_flags = CatFlags::CONFIG_ON,
            "tldr" => args.cat_flags = CatFlags::TLDR,
            "help" => return CLI.command_print_help(Some(args.pager_flags)).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "user" => args.runtime_scope = RuntimeScope::User,
            "boot" => args.boot = true,
            "graceful" => args.graceful = true,
            "prefix" => args.include_prefixes.push(opts.arg().into()),
            "exclude-prefix" => args.exclude_prefixes.push(opts.arg().into()),
            "E" => exclude_default_prefixes(&mut args),
            "root" => args.root = parse_path_argument(opts.arg(), false)?,
            "image" => {
                args.image = parse_path_argument(opts.arg(), false)?;
                exclude_default_prefixes(&mut args);
            }
            "image-policy" => args.image_policy = Some(parse_image_policy_argument(opts.arg())?),
            "replace" => {
                if !path_is_absolute(opts.arg()) {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "The argument to --replace= must be an absolute path."
                    ));
                }
                if !opts.arg().ends_with(".conf") {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "The argument to --replace= must have the extension '.conf'."
                    ));
                }
                args.replace = Some(opts.arg().into());
            }
            "dry-run" => args.dry_run = true,
            "inline" => args.inline = true,
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }
    args.config = opts.args();

    let cat = args.cat_flags != CatFlags::CONFIG_OFF;
    let message = if args.operation.is_empty() && !cat {
        "You need to specify at least one of --clean, --create, --remove, or --purge."
    } else if args.operation.contains(OperationMask::PURGE) && args.config.is_empty() {
        "Refusing --purge without specification of a configuration file."
    } else if args.replace.is_some() && cat {
        "Option --replace= is not supported with --cat-config/--tldr."
    } else if args.inline && cat {
        "Option --inline is not supported with --cat-config/--tldr."
    } else if args.replace.is_some() && args.config.is_empty() {
        "When --replace= is given, some configuration items must be specified."
    } else if args.root.is_some() && args.runtime_scope == RuntimeScope::User {
        "Combination of --user and --root= is not supported."
    } else if args.image.is_some() && args.root.is_some() {
        "Please specify either --root= or --image=, the combination of both is not supported."
    } else {
        return Ok(Some(args));
    };
    Err(log_error_synthetic!(Errno::EINVAL, "{message}"))
}

fn user_config_paths() -> Result<Vec<String>> {
    let (mut dirs, data_dirs) = user_search_dirs(Some("/user-tmpfiles.d"))?;
    match xdg_user_runtime_dir(Some("/user-tmpfiles.d")) {
        Ok(runtime_config) => dirs.push(runtime_config),
        Err(e) if errno_is_noinfo(e) => {}
        Err(e) => return Err(e),
    }
    for dir in data_dirs {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    path_strv_make_absolute_cwd(&mut dirs)?;
    Ok(dirs)
}

fn cat_config(args: &Args, config_dirs: &[String]) -> Result {
    let (files, _) = conf_files_list_with_replacement(
        args.root.as_deref(),
        config_dirs,
        args.replace.as_deref(),
    )?;
    pager_open(args.pager_flags);
    cat_files(None, &files, args.cat_flags)
}

fn parent_name(fd: BorrowedFd) -> String {
    fd_get_path(fd).unwrap_or_else(|_| "...".into())
}

/// Removes `name` if it is of another type than `mode`. The error is ENOENT if it is not there, or not
/// any more. `parent_st` is to follow symlinks, but only if whoever put it there may do that to us.
fn rm_if_wrong_type_safe(
    args: &Args,
    mode: libc::mode_t,
    parent_fd: BorrowedFd,
    parent_st: Option<&FileStat>,
    name: &str,
) -> Result {
    if mode == 0 {
        return Ok(());
    }
    if !filename_is_valid(name) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "\"{name}\" is not a valid filename."
        ));
    }

    let harder = RemoveFlags::CHMOD | RemoveFlags::CHMOD_RESTORE;
    let stat = |flags| fstatat_harder(parent_fd, name, flags, harder);
    let nofollow = if parent_st.is_some() {
        AtFlags::empty()
    } else {
        AtFlags::AT_SYMLINK_NOFOLLOW
    };
    let mut st = stat(nofollow).map_err(|e| {
        let level = if e == Errno::ENOENT {
            LOG_DEBUG
        } else {
            LOG_ERR
        };
        log_full_errno!(
            level,
            e,
            "Failed to stat \"{}/{name}\"",
            parent_name(parent_fd)
        )
    })?;
    if parent_st.is_some_and(|parent_st| stat_unsafe_transition(parent_st, &st)) {
        return Err(log_error_synthetic!(
            Errno::ENOLINK,
            "Unsafe transition from \"{}\" to \"{name}\".",
            parent_name(parent_fd)
        ));
    }
    if file_type(&st) == mode {
        return Ok(());
    }

    let parent = parent_name(parent_fd);
    log_notice!(
        "Wrong file type 0o{:o}; rm -rf \"{parent}/{name}\"",
        file_type(&st)
    );

    // The symlink has to go, and not what it refers to.
    if parent_st.is_some() {
        st = stat(AtFlags::AT_SYMLINK_NOFOLLOW)
            .map_err(|e| log_error_errno!(e, "Failed to stat \"{parent}/{name}\""))?;
    }
    let flags = if parent_st.is_some() {
        libc::AT_SYMLINK_FOLLOW
    } else {
        0
    };
    match is_mount_point_at(parent_fd, name, flags) {
        Ok(false) => {}
        Ok(true) => {
            return Err(log_error_synthetic!(
                Errno::EBUSY,
                "Not removing  \"{parent}/{name}\" because it is a mount point."
            ));
        }
        Err(e) => {
            log_warning_errno!(
                e,
                "Failed to check if  \"{parent}/{name}\" is a mount point; continuing"
            );
        }
    }

    if args.dry_run {
        sd_basic::log_info!("Would remove {parent}/{name}");
        return Err(Errno::ENOENT);
    }
    log_debug!("Removing {parent}/{name}");
    let how = if file_type(&st) == libc::S_IFDIR {
        let flags = OFlag::O_NOCTTY | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY;
        let child_fd = openat(parent_fd, name, flags, Mode::empty())
            .map_err(|e| log_error_errno!(e, "Failed to open \"{parent}/{name}\""))?;
        rm_rf_children(
            child_fd,
            RemoveFlags::ROOT | RemoveFlags::SUBVOLUME | RemoveFlags::PHYSICAL,
            Some(&st),
        )
        .map_err(|e| log_error_errno!(e, "Failed to remove contents of \"{parent}/{name}\""))?;
        UnlinkatFlags::RemoveDir
    } else {
        UnlinkatFlags::NoRemoveDir
    };
    unlinkat_harder(parent_fd, name, how, harder)
        .map_err(|e| log_error_errno!(e, "Failed to remove \"{parent}/{name}\""))?;
    Err(Errno::ENOENT)
}

/// Makes the parents of `path` directories, whatever they were. The last component is removed if it is
/// not of the type `child_mode`, unless that is 0.
fn mkdir_parents_rm_if_wrong_type(c: &Context, child_mode: libc::mode_t, path: &str) -> Result {
    let args = &c.args;
    if !is_path(path) {
        return rm_if_wrong_type_safe(args, child_mode, AT_FDCWD, None, path);
    }
    if child_mode != 0 && path.ends_with('/') {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Trailing path separators are only allowed if child_mode is not set; got \"{path}\""
        ));
    }

    let flags = OFlag::O_NOCTTY | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY;
    let start = if path_is_absolute(path) { "/" } else { "." };
    let mut parent_fd: OwnedFd = openat(AT_FDCWD, start, flags, Mode::empty())
        .map_err(|e| log_error_errno!(e, "Failed to open root"))?;
    let mut parent_st =
        fstat(&parent_fd).map_err(|e| log_error_errno!(e, "Failed to stat root"))?;

    let mut components: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
    let last = if path.ends_with('/') {
        ""
    } else {
        components.pop().unwrap_or("")
    };
    for t in components {
        let fd = parent_fd.as_fd();
        let mut r = rm_if_wrong_type_safe(args, libc::S_IFDIR, fd, Some(&parent_st), t);
        if r == Err(Errno::ENOENT) {
            // There may still be a dangling symlink.
            r = rm_if_wrong_type_safe(args, libc::S_IFDIR, fd, None, t);
        }
        match r {
            Err(Errno::ENOENT) if args.dry_run => {}
            Err(Errno::ENOENT) => {
                let _umask = UmaskGuard::new(0);
                mkdirat_label(fd, t, 0o755, c.label_context.as_ref()).map_err(|e| {
                    log_error_errno!(e, "Failed to mkdir \"{t}\" at \"{}\"", parent_name(fd))
                })?;
            }
            r => r?,
        }

        let next_fd = openat(fd, t, flags, Mode::empty()).map_err(|e| {
            log_error_errno!(e, "Failed to open \"{t}\" at \"{}\"", parent_name(fd))
        })?;
        parent_st = fstat(&next_fd).map_err(|e| {
            log_error_errno!(e, "Failed to stat \"{t}\" at \"{}\"", parent_name(fd))
        })?;
        parent_fd = next_fd;
    }
    rm_if_wrong_type_safe(args, child_mode, parent_fd.as_fd(), None, last)
}

fn mkdir_parents_item(c: &Context, i: &Item, child_mode: libc::mode_t) -> Result {
    if i.try_replace {
        match mkdir_parents_rm_if_wrong_type(c, child_mode, &i.path) {
            Err(Errno::ENOENT) => {}
            r => return r,
        }
    } else if !c.args.dry_run {
        let _umask = UmaskGuard::new(0);
        let _ = mkdirat_parents_label(AT_FDCWD, &i.path, 0o755, c.label_context.as_ref());
    }
    Ok(())
}

fn create_item(c: &Context, i: &Item) -> Result {
    use ItemType::*;

    log_debug!(
        "Running create action for entry {} {}",
        i.type_.as_char(),
        i.path
    );

    match i.type_ {
        IgnorePath | IgnoreDirectoryPath | RemovePath | RecursiveRemovePath => Ok(()),

        TruncateFile | CreateFile => {
            mkdir_parents_item(c, i, libc::S_IFREG)?;
            if i.type_ == TruncateFile || i.append_or_force {
                truncate_file(c, i, &i.path)
            } else {
                create_file(c, i, &i.path)
            }
        }
        CopyFiles => {
            mkdir_parents_item(c, i, 0)?;
            copy_files(c, i)
        }
        WriteFile => glob_item(c, i, write_one_file),
        CreateDirectory | TruncateDirectory => {
            mkdir_parents_item(c, i, libc::S_IFDIR)?;
            create_directory(c, i, &i.path)
        }
        CreateSubvolume | CreateSubvolumeInheritQuota | CreateSubvolumeNewQuota => {
            mkdir_parents_item(c, i, libc::S_IFDIR)?;
            create_subvolume(c, i, &i.path)
        }
        EmptyDirectory => glob_item(c, i, empty_directory),
        CreateFifo => {
            mkdir_parents_item(c, i, libc::S_IFIFO)?;
            create_fifo(c, i)
        }
        CreateSymlink => {
            mkdir_parents_item(c, i, libc::S_IFLNK)?;
            create_symlink(c, i)
        }
        CreateBlockDevice | CreateCharDevice => {
            if have_effective_cap(CAP_MKNOD) != Ok(true) {
                // As in most containers, which have no use for more device nodes either.
                log_debug!(
                    "We lack CAP_MKNOD, skipping creation of device node {}.",
                    i.path
                );
                return Ok(());
            }
            let file_type = if i.type_ == CreateBlockDevice {
                libc::S_IFBLK
            } else {
                libc::S_IFCHR
            };
            mkdir_parents_item(c, i, file_type)?;
            create_device(c, i, file_type)
        }

        AdjustMode | RelabelPath => glob_item(c, i, path_set_perms),
        RecursiveRelabelPath => glob_item_recursively(c, i, fd_set_perms),
        SetXattr => glob_item(c, i, path_set_xattrs),
        RecursiveSetXattr => glob_item_recursively(c, i, fd_set_xattrs),
        SetAcl => glob_item(c, i, path_set_acls),
        RecursiveSetAcl => glob_item_recursively(c, i, fd_set_acls),
        SetFcaps => glob_item(c, i, path_set_caps),
        RecursiveSetFcaps => glob_item_recursively(c, i, fd_set_caps),
        SetAttribute => glob_item(c, i, path_set_attribute),
        RecursiveSetAttribute => glob_item_recursively(c, i, fd_set_attribute),
    }
}

fn process_item(c: &Context, i: &Item, operation: OperationMask) -> Result {
    if i.done.get().contains(operation) {
        return Ok(());
    }
    i.done.set(i.done.get() | operation);

    // Whether a pattern matches something below an autofs is hard to tell, so only look at the rest.
    let mut path = i.path.as_str();
    if string_is_glob(path) {
        match glob_non_glob_prefix(path) {
            Ok(prefix) => path = prefix,
            Err(Errno::ENOENT) => {}
            Err(e) => return Err(log_debug_errno!(e, "Failed to deglob path")),
        }
    }
    let flags = ChaseFlags::NO_AUTOFS | ChaseFlags::NONEXISTENT | ChaseFlags::WARN;
    match chase(path, c.args.root.as_deref(), flags) {
        Ok(_) => {}
        Err(e @ Errno::EREMOTE) => {
            log_notice_errno_field!(e, "Skipping {}", i.path);
            return Ok(());
        }
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to determine whether '{}' is below autofs, ignoring",
                i.path
            );
        }
    }

    let run = |op, action: fn(&Context, &Item) -> Result| {
        if operation.contains(op) {
            action(c, i)
        } else {
            Ok(())
        }
    };
    let mut r = run(OperationMask::CREATE, create_item);
    // Only here.
    if i.allow_failure {
        r = Ok(());
    }
    r = r.and(run(OperationMask::REMOVE, clean::remove_item));
    r = r.and(run(OperationMask::CLEAN, clean::clean_item));
    r.and(run(OperationMask::PURGE, clean::purge_item))
}

/// Parents are created before what is in them, and cleaned up after it.
fn process_item_array(c: &Context, array: usize, operation: OperationMask) -> Result {
    let array = &c.arrays[array];
    let mut r = Ok(());
    if operation.contains(OperationMask::CREATE)
        && let Some(parent) = array.parent
    {
        r = process_item_array(c, parent, OperationMask::CREATE);
    }
    let others = operation - OperationMask::CREATE;
    if !others.is_empty() {
        for child in &array.children {
            r = r.and(process_item_array(c, *child, others));
        }
    }
    for i in &array.items {
        r = r.and(process_item(c, i, operation));
    }
    r
}

/// Lines of type X have no age of their own, they take over that of the directory they are about, or of
/// the closest one above.
fn inherit_ages(c: &mut Context) {
    use ItemType::*;

    let is_directory = |i: &Item| {
        matches!(
            i.type_,
            CreateDirectory
                | TruncateDirectory
                | CreateSubvolume
                | CreateSubvolumeInheritQuota
                | CreateSubvolumeNewQuota
        )
    };
    for ia in 0..c.arrays.len() {
        for n in 0..c.arrays[ia].items.len() {
            let i = &c.arrays[ia].items[n];
            if i.type_ != IgnoreDirectoryPath {
                continue;
            }

            let mut candidate: Option<&Item> = None;
            for ja in c.items.values() {
                for j in c.arrays[*ja].items.iter().filter(|j| is_directory(j)) {
                    if path_equal(&j.path, &i.path) {
                        candidate = Some(j);
                        break;
                    }
                    let better = match candidate {
                        Some(found) => {
                            path_startswith(&j.path, &found.path).is_some()
                                && fnmatch(&i.path, &j.path, libc::FNM_PATHNAME | libc::FNM_PERIOD)
                        }
                        None => path_startswith(&i.path, &j.path).is_some(),
                    };
                    if better {
                        candidate = Some(j);
                    }
                }
            }
            if let Some((age, file, dir)) = candidate
                .filter(|j| j.age.is_some())
                .map(|j| (j.age, j.age_by_file, j.age_by_dir))
            {
                let i = &mut c.arrays[ia].items[n];
                (i.age, i.age_by_file, i.age_by_dir) = (age, file, dir);
            }
        }
    }
}

fn read_config_file(
    c: &mut Context,
    config_dirs: &[String],
    name: &str,
    ignore_enoent: bool,
    invalid_config: &mut bool,
) -> Result {
    let root = c.args.root.clone();
    let mut parse = |fname: &str, line: u32, buffer: &str, invalid: Option<&mut bool>| {
        let mut unused = false;
        parse_line(c, fname, line, buffer, invalid.unwrap_or(&mut unused))
    };
    if conf_file_read(
        root.as_deref(),
        config_dirs,
        name,
        &mut parse,
        ignore_enoent,
        Some(invalid_config),
    )? {
        inherit_ages(c);
    }
    Ok(())
}

fn parse_arguments(c: &mut Context, config_dirs: &[String], invalid_config: &mut bool) -> Result {
    for (arg, pos) in c.args.config.clone().iter().zip(1..) {
        if c.args.inline {
            let mut invalid_arg = false;
            let r = parse_line(c, "(argument)", pos, arg, &mut invalid_arg);
            if invalid_arg {
                *invalid_config = true;
            } else {
                r?;
            }
        } else {
            read_config_file(c, config_dirs, arg, false, invalid_config)?;
        }
    }
    Ok(())
}

fn read_config_files(c: &mut Context, config_dirs: &[String], invalid_config: &mut bool) -> Result {
    let (files, p) = conf_files_list_with_replacement(
        c.args.root.as_deref(),
        config_dirs,
        c.args.replace.as_deref(),
    )?;
    for f in files {
        if p.as_ref().is_some_and(|p| path_equal(&f, p)) {
            log_debug!("Parsing arguments at position \"{f}\"…");
            parse_arguments(c, config_dirs, invalid_config)?;
        } else {
            // Whatever is wrong with it has been logged.
            let _ = read_config_file(c, config_dirs, &f, true, invalid_config);
        }
    }
    Ok(())
}

fn read_credential_lines(c: &mut Context, invalid_config: &mut bool) -> Result {
    let d = match get_credentials_dir() {
        Ok(d) => d,
        Err(Errno::ENXIO) => return Ok(()),
        Err(e) => return Err(log_error_errno!(e, "Failed to get credentials directory")),
    };
    let _ = read_config_file(
        c,
        &[],
        &path_join(&[&d, "tmpfiles.extra"]),
        true,
        invalid_config,
    );
    Ok(())
}

/// Links the lines of each path with those of the closest path above it.
fn link_parents(c: &mut Context) {
    for a in c.items.values().chain(c.globs.values()) {
        let Some(first) = c.arrays[*a].items.first() else {
            continue;
        };
        let parent = path_prefixes(&first.path)
            .iter()
            .find_map(|prefix| c.items.get(prefix).or_else(|| c.globs.get(prefix)).copied());
        if let Some(parent) = parent {
            c.arrays[parent].children.push(*a);
            c.arrays[*a].parent = Some(parent);
        }
    }
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };
    log_setup();

    // Without it there is hardly anything that works, so say why.
    if proc_mounted() == Ok(false) {
        return Err(log_error_synthetic!(
            Errno::ENOSYS,
            "/proc/ is not mounted, but required for successful operation of systemd-tmpfiles. Please mount \
             /proc/. Alternatively, consider using the --root= or --image= switches."
        ));
    }

    // There is one for each level of a directory tree.
    let _ = rlimit_nofile_bump(Some(HIGH_RLIMIT_NOFILE));

    let config_dirs = if args.runtime_scope == RuntimeScope::User {
        user_config_paths()
            .map_err(|e| log_error_errno!(e, "Failed to initialize configuration directory list"))?
    } else {
        conf_paths("tmpfiles.d")
    };
    if log_enabled(LOG_DEBUG) {
        let root = args.root.as_deref().unwrap_or("");
        let t: String = config_dirs
            .iter()
            .map(|d| format!("\n\t{}", path_join(&[root, d])))
            .collect();
        log_debug!("Looking for configuration files in (higher priority first):{t}");
    }

    if args.cat_flags != CatFlags::CONFIG_OFF {
        return cat_config(&args, &config_dirs).map(|()| 0);
    }
    if should_bypass("SYSTEMD_TMPFILES") {
        return Ok(0);
    }
    umask(Mode::from_bits_truncate(0o022));
    mac_init()?;

    let mut c = Context::new(args);
    let mut _loop_device = None;
    if let Some(image) = &c.args.image {
        let flags = DissectImageFlags::GENERIC_ROOT
            | DissectImageFlags::REQUIRE_ROOT
            | DissectImageFlags::VALIDATE_OS
            | DissectImageFlags::RELAX_VAR_CHECK
            | DissectImageFlags::FSCK
            | DissectImageFlags::GROWFS
            | DissectImageFlags::ALLOW_USERSPACE_VERITY;
        let (mounted_dir, _, device) =
            mount_image_privately_interactively(image, c.args.image_policy.as_ref(), flags)?;
        c.args.root = Some(mounted_dir);
        _loop_device = Some(device);
    }
    let root = c.args.root.as_deref();
    c.label_context = mac_label_context_new(root).map_err(|e| {
        let root = root.unwrap_or_default();
        log_error_errno!(e, "Failed to initialize label context for root '{root}'")
    })?;

    // Files on the command line are the whole configuration, unless --replace= says where they belong.
    let mut invalid_config = false;
    if c.args.replace.is_some() || c.args.config.is_empty() {
        read_config_files(&mut c, &config_dirs, &mut invalid_config)?;
    } else {
        parse_arguments(&mut c, &config_dirs, &mut invalid_config)?;
    }
    read_credential_lines(&mut c, &mut invalid_config)?;
    link_parents(&mut c);

    // Clean up first, and then create on top of that.
    let mut r = Ok(());
    for phase in [
        OperationMask::PURGE,
        OperationMask::REMOVE | OperationMask::CLEAN,
        OperationMask::CREATE,
    ] {
        let op = c.args.operation & phase;
        if op.is_empty() {
            continue;
        }
        // Patterns mostly change what the others create, hence they come second.
        for a in c.items.values().chain(c.globs.values()) {
            r = r.and(process_item_array(&c, *a, op));
        }
    }

    match r {
        Err(e) if errno_is_resource(e) => Err(e),
        _ if invalid_config => Ok(EX_DATAERR),
        Err(_) => Ok(EX_CANTCREAT),
        Ok(()) => Ok(0),
    }
}

fn main() -> ExitCode {
    main_function_with_positive_failure(run)
}
