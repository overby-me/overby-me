//! systemd-import-fs: `src/import/import-fs.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libselinux.so.1";
}

use std::cell::RefCell;
use std::ffi::OsString;
use std::os::fd::AsFd;
use std::process::ExitCode;

use nix::fcntl::{AT_FDCWD, OFlag, open};
use nix::sys::stat::Mode;
use sd_basic::btrfs_util::{BtrfsSnapshotFlags, btrfs_subvol_snapshot_at_full};
use sd_basic::copy::{CopyFlags, CopyTreeOptions, copy_directory_at_full};
use sd_basic::fd_util::fd_get_path;
use sd_basic::format_util::format_bytes;
use sd_basic::mkdir::mkdir_parents_label;
use sd_basic::os_util::{ImageClass, image_name_is_valid};
use sd_basic::path_util::{path_extract_filename, path_is_absolute, path_is_valid, path_join};
use sd_basic::rm_rf::{RemoveFlags, rm_rf};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::signal_util::BlockSignals;
use sd_basic::string_util::empty_or_dash;
use sd_basic::time::{RateLimit, USEC_PER_MSEC};
use sd_basic::tmpfile_util::tempfn_random;
use sd_basic::{Errno, Result, log_error_errno, log_error_errno_field, log_info, log_notice};
use sd_machine_shared::discover_image::{image_exists, image_root_pick};
use sd_shared::import_util::import_assign_pool_quota_and_warn;
use sd_shared::install_file::{InstallFileFlags, install_file};
use sd_shared::libarchive_util::setlocale_from_environment;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, SYSTEM, USER, VERSION, option_long};
use sd_shared::parse_argument::{parse_boolean_argument, parse_path_argument};
use sd_shared::verbs::{Cli, CommandDescription, VERB_ANY, VerbFlags, command, verb};
use sd_varlink::json::FormatFlags;
use systemd_import::import_common::{ImportFlags, import_mangle_os_tree};

struct Args {
    force: bool,
    read_only: bool,
    btrfs_subvol: bool,
    btrfs_quota: bool,
    sync: bool,
    direct: bool,
    image_root: String,
    class: ImageClass,
    runtime_scope: Option<RuntimeScope>,
}

struct ProgressInfo {
    limit: RateLimit,
    path: String,
    size: u64,
    started: bool,
    logged_incomplete: bool,
    bps: Option<u64>,
}

impl ProgressInfo {
    fn show(&mut self) {
        if !self.limit.below() {
            return;
        }
        // The first message comes too early to be of interest.
        if !self.started {
            self.started = true;
            return;
        }
        if !self.logged_incomplete {
            log_notice!(
                "(Note: file list shown below is incomplete, and is intended as sporadic progress report only.)"
            );
            self.logged_incomplete = true;
        }
        let (path, size) = (&self.path, format_bytes(self.size));
        match self.bps {
            _ if self.size == 0 => log_info!("Copying tree, currently at '{path}'..."),
            None => log_info!("Copying tree, currently at '{path}' (@{size})..."),
            Some(bps) => log_info!(
                "Copying tree, currently at '{path}' (@{size}, {}/s)...",
                format_bytes(bps)
            ),
        }
    }
}

/// Removes the tree when dropped, unless the path was taken.
struct TemporaryTree(Option<String>);

impl Drop for TemporaryTree {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = rm_rf(
                path,
                RemoveFlags::ROOT | RemoveFlags::PHYSICAL | RemoveFlags::SUBVOLUME,
            );
        }
    }
}

/// The name for the messages, and where the tree goes.
fn find_destination(args: &Args, local: Option<&str>) -> Result<(String, String)> {
    if args.direct {
        let Some(local) = local else {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "No local path specified."
            ));
        };
        let final_path = if path_is_absolute(local) {
            local.to_owned()
        } else {
            path_join(&[&args.image_root, local])
        };
        if !path_is_valid(&final_path) {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Local path name '{final_path}' is not valid."
            ));
        }
        return Ok((local.to_owned(), final_path));
    }

    let local = match local {
        Some(local) if !image_name_is_valid(local) => {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Local image name '{local}' is not valid."
            ));
        }
        Some(local) => local,
        None => "imported",
    };
    if !args.force
        && image_exists(args.runtime_scope, args.class, local, None)
            .map_err(|e| log_error_errno!(e, "Failed to check whether image '{local}' exists"))?
    {
        return Err(log_error_synthetic!(
            Errno::EEXIST,
            "Image '{local}' already exists."
        ));
    }
    Ok((local.to_owned(), path_join(&[&args.image_root, local])))
}

fn copy_tree(args: &Args, source: std::os::fd::BorrowedFd, dest: &str) -> Result {
    let progress = RefCell::new(ProgressInfo {
        limit: RateLimit::new(200 * USEC_PER_MSEC, 1),
        path: String::new(),
        size: 0,
        started: false,
        logged_incomplete: false,
        bps: None,
    });
    let mut progress_path = |path: &str, _: &nix::sys::stat::FileStat| {
        let mut p = progress.borrow_mut();
        path.clone_into(&mut p.path);
        p.size = 0;
        p.show();
        Ok(())
    };
    let mut progress_bytes = |nbytes: u64, bps: Option<u64>| {
        let mut p = progress.borrow_mut();
        p.size += nbytes;
        p.bps = bps;
        p.show();
        Ok(())
    };

    let _block = BlockSignals::new(&[libc::SIGINT, libc::SIGTERM])?;
    let r = if args.btrfs_subvol {
        let flags = BtrfsSnapshotFlags::FALLBACK_COPY
            | BtrfsSnapshotFlags::FALLBACK_DIRECTORY
            | BtrfsSnapshotFlags::RECURSIVE
            | BtrfsSnapshotFlags::SIGINT
            | BtrfsSnapshotFlags::SIGTERM;
        btrfs_subvol_snapshot_at_full(
            source,
            "",
            AT_FDCWD,
            dest,
            flags,
            Some(&mut progress_path),
            Some(&mut progress_bytes),
        )
    } else {
        let mut flags =
            CopyFlags::SAME_MOUNT | CopyFlags::HARDLINKS | CopyFlags::SIGINT | CopyFlags::SIGTERM;
        flags.set(CopyFlags::MERGE_EMPTY, args.direct);
        let mut options = CopyTreeOptions {
            flags,
            progress_path: Some(&mut progress_path),
            progress_bytes: Some(&mut progress_bytes),
            ..CopyTreeOptions::default()
        };
        copy_directory_at_full(source, "", AT_FDCWD, dest, &mut options)
    };
    match r {
        Ok(_) => Ok(()),
        Err(Errno::EINTR) => Err(log_error_errno_field!(Errno::EINTR, "Copy cancelled.")),
        Err(e) => Err(log_error_errno!(e, "Failed to copy directory")),
    }
}

fn verb_import_fs(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let given = |i: usize| {
        argv.get(i)
            .map(String::as_str)
            .filter(|s| !empty_or_dash(s))
    };
    let path = given(1);
    let l;
    let local = match path {
        _ if argv.len() >= 3 => given(2),
        Some(path) => {
            l = path_extract_filename(path).map_err(|e| {
                log_error_errno!(e, "Failed to extract filename from path '{path}'")
            })?;
            Some(l.as_str())
        }
        None => None,
    };
    let (local, final_path) = find_destination(args, local)?;

    let stdin = std::io::stdin();
    let open_fd = match path {
        Some(path) => {
            let flags = OFlag::O_DIRECTORY | OFlag::O_RDONLY | OFlag::O_CLOEXEC;
            let fd = open(path, flags, Mode::empty())
                .map_err(|e| log_error_errno!(e, "Failed to open directory to import"))?;
            log_info!("Importing '{path}', saving as '{local}'.");
            Some(fd)
        }
        None => {
            let pretty = fd_get_path(stdin.as_fd()).unwrap_or_default();
            log_info!("Importing '{pretty}', saving as '{local}'.");
            None
        }
    };
    let fd = open_fd.as_ref().map_or_else(|| stdin.as_fd(), AsFd::as_fd);

    log_info!("Operating on image directory '{}'.", args.image_root);
    if !args.sync {
        log_info!("File system synchronization on completion is off.");
    }

    let mut temporary = TemporaryTree(None);
    let dest = if args.direct {
        if args.force {
            let _ = rm_rf(
                &final_path,
                RemoveFlags::ROOT | RemoveFlags::PHYSICAL | RemoveFlags::SUBVOLUME,
            );
        }
        final_path.clone()
    } else {
        temporary
            .0
            .insert(tempfn_random(&final_path, None)?)
            .clone()
    };

    let _ = mkdir_parents_label(&dest, 0o700);

    copy_tree(args, fd, &dest)?;

    import_mangle_os_tree(&dest, None, ImportFlags::empty())?;

    if args.btrfs_quota {
        if !args.direct {
            let _ = import_assign_pool_quota_and_warn(&args.image_root);
        }
        let _ = import_assign_pool_quota_and_warn(&dest);
    }

    let mut flags = InstallFileFlags::empty();
    flags.set(InstallFileFlags::REPLACE, args.force);
    flags.set(InstallFileFlags::READ_ONLY, args.read_only);
    flags.set(InstallFileFlags::SYNCFS, args.sync);
    let target = (!args.direct).then_some(final_path.as_str());
    install_file(AT_FDCWD, &dest, AT_FDCWD, target, flags)
        .map_err(|e| log_error_errno!(e, "Failed to install directory as '{final_path}'"))?;
    temporary.0 = None;

    log_info!("Directory '{final_path} successfully installed. Exiting.");
    Ok(0)
}

fn verb_help(_: &[String], _: usize, _: &mut Args) -> Result<i32> {
    CLI.command_print_help(None)
}

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option_long("force", "", "Force creation of image"),
    option_long("image-root", "PATH", "Image root directory"),
    option_long("read-only", "", "Create a read-only image"),
    option_long("direct", "", "Import directly to specified directory"),
    option_long(
        "btrfs-subvol",
        "BOOL",
        "Controls whether to create a btrfs subvolume instead of a directory",
    ),
    option_long(
        "btrfs-quota",
        "BOOL",
        "Controls whether to set up quota for btrfs subvolume",
    ),
    option_long(
        "sync",
        "BOOL",
        "Controls whether to sync() before completing",
    ),
    option_long(
        "class",
        "CLASS",
        "Select image class (machine, sysext, confext, portable)",
    ),
    SYSTEM,
    USER,
    INTROSPECT_CLI,
];

static CLI: Cli<Args> = Cli {
    items: &[
        command(CommandDescription {
            names: &["systemd-import-fs"],
            abstract_: "Import container images from file system directories.",
            ..CommandDescription::EMPTY
        }),
        verb(
            verb_import_fs,
            "run",
            &["DIRECTORY [NAME]"],
            2,
            3,
            VerbFlags::empty(),
            "Import a directory",
        ),
        verb(
            verb_help,
            "help",
            &[],
            VERB_ANY,
            VERB_ANY,
            VerbFlags::empty(),
            "",
        ),
    ],
    options: OPTIONS,
};

/// `None` if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>, args: &mut Args) -> Result<Option<Vec<String>>> {
    let mut image_root = None;
    let mut opts = CLI.option_parser(argv);
    while let Some(option) = opts.option_parse()? {
        let arg = opts.optional_arg().unwrap_or_default();
        match option {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "force" => args.force = true,
            "image-root" => image_root = parse_path_argument(arg, false)?,
            "read-only" => args.read_only = true,
            "direct" => args.direct = true,
            "btrfs-subvol" => {
                args.btrfs_subvol = parse_boolean_argument("--btrfs-subvol=", Some(arg))?;
            }
            "btrfs-quota" => {
                args.btrfs_quota = parse_boolean_argument("--btrfs-quota=", Some(arg))?;
            }
            "sync" => args.sync = parse_boolean_argument("--sync=", Some(arg))?,
            "class" => {
                args.class = ImageClass::from_string(arg).ok_or_else(|| {
                    log_error_errno_field!(
                        Errno::EINVAL,
                        "Failed to parse --class= argument: {arg}"
                    )
                })?;
            }
            "system" => args.runtime_scope = Some(RuntimeScope::System),
            "user" => args.runtime_scope = Some(RuntimeScope::User),
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }
    args.image_root = match image_root {
        Some(root) => root,
        None => {
            let scope = args.runtime_scope.unwrap_or(RuntimeScope::System);
            image_root_pick(scope, args.class, false)
                .map_err(|e| log_error_errno!(e, "Failed to pick image root"))?
        }
    };
    Ok(Some(opts.args()))
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    setlocale_from_environment();
    log_setup();

    let mut args = Args {
        force: false,
        read_only: false,
        btrfs_subvol: true,
        btrfs_quota: true,
        sync: true,
        direct: false,
        image_root: String::new(),
        class: ImageClass::Machine,
        runtime_scope: None,
    };
    let Some(argv) = parse_argv(argv, &mut args)? else {
        return Ok(0);
    };
    CLI.dispatch_verb(&argv, &mut args)
}

fn main() -> ExitCode {
    main_function(run)
}
