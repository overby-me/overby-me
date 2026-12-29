//! systemd-import: `src/import/import.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libarchive.so.13", "libbz2.so.1", "liblz4.so.1", "liblzma.so.5", "libselinux.so.1", "libz.so.1", "libzstd.so.1";
}

mod import_raw;
mod import_tar;

use std::ffi::OsString;
use std::os::fd::{AsFd, OwnedFd};
use std::process::ExitCode;
use std::rc::Rc;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use sd_basic::env_util::getenv_bool;
use sd_basic::fd_util::fd_get_path;
use sd_basic::os_util::{ImageClass, image_name_is_valid};
use sd_basic::parse_util::{parse_size, safe_atou64};
use sd_basic::path_util::{path_extract_filename, path_is_absolute, path_is_valid, path_join};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::signal_util::ignore_signals;
use sd_basic::string_util::empty_or_dash;
use sd_basic::{Errno, Result, log_error_errno, log_info, log_warning_errno};
use sd_daemon_shared::daemon::event_loop;
use sd_daemon_shared::{Daemon, application};
use sd_event::Handler;
use sd_machine_shared::discover_image::{image_exists, image_root_pick};
use sd_shared::import_util::{raw_strip_suffixes, tar_strip_suffixes};
use sd_shared::libarchive_util::setlocale_from_environment;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, SYSTEM, USER, VERSION, option_long};
use sd_shared::parse_argument::{parse_boolean_argument, parse_path_argument};
use sd_shared::verbs::{Cli, CommandDescription, VERB_ANY, VerbFlags, command, verb};
use sd_varlink::json::FormatFlags;
use systemd_import::import_common::{ImportFlags, import_allocate_event_with_signals};

use crate::import_raw::RawImport;
use crate::import_tar::TarImport;

struct Args {
    image_root: String,
    import_flags: ImportFlags,
    offset: Option<u64>,
    size_max: Option<u64>,
    class: ImageClass,
    runtime_scope: Option<RuntimeScope>,
}

enum Import {
    Tar(TarImport),
    Raw(RawImport),
}

struct App {
    daemon: Daemon<App>,
    import: Import,
}

application!(App, daemon);

fn on_input() -> Handler<App> {
    Rc::new(|m: &mut App, _, _| {
        let r = match &mut m.import {
            Import::Tar(i) => i.process(),
            Import::Raw(i) => i.process(),
        };
        if let Some(r) = r {
            if r.is_ok() {
                log_info!("Operation completed successfully.");
            }
            m.daemon.exit(r.err().map_or(0, |e| e as i32));
        }
        Ok(())
    })
}

/// Runs the import. The exit code of the event loop is the errno of what went wrong, or 0.
fn run_import(m: &mut App) -> Result<i32> {
    let r = event_loop(m).map_err(|e| log_error_errno!(e, "Failed to run event loop"))?;
    log_info!("Exiting.");
    if r == 0 {
        Ok(0)
    } else {
        Err(Errno::from_raw(r))
    }
}

fn normalize_local(args: &Args, local: Option<&str>) -> Result<String> {
    if args.import_flags.contains(ImportFlags::DIRECT) {
        let Some(local) = local else {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "No local path specified."
            ));
        };
        let local = if path_is_absolute(local) {
            local.to_owned()
        } else {
            path_join(&[&args.image_root, local])
        };
        if !path_is_valid(&local) {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Local path name '{local}' is not valid."
            ));
        }
        return Ok(local);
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
    if !args.import_flags.contains(ImportFlags::FORCE)
        && image_exists(args.runtime_scope, args.class, local, None)
            .map_err(|e| log_error_errno!(e, "Failed to check whether image '{local}' exists"))?
    {
        return Err(log_error_synthetic!(
            Errno::EEXIST,
            "Image '{local}' already exists."
        ));
    }
    Ok(local.to_owned())
}

fn open_source(args: &Args, path: Option<&str>, local: &str) -> Result<OwnedFd> {
    let (fd, source) = match path {
        Some(path) => {
            let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOCTTY;
            let fd = open(path, flags, Mode::empty())
                .map_err(|e| log_error_errno!(e, "Failed to open source file '{path}'"))?;
            (fd, path.to_owned())
        }
        None => {
            let stdin = std::io::stdin();
            let fd = stdin.as_fd().try_clone_to_owned().map_err(|e| {
                log_error_errno!(
                    sd_basic::errno::errno_of(&e),
                    "Failed to duplicate standard input"
                )
            })?;
            (fd, fd_get_path(stdin.as_fd()).unwrap_or_default())
        }
    };

    match args.offset {
        Some(offset) => log_info!("Importing '{source}', saving at offset {offset} in '{local}'."),
        None => log_info!("Importing '{source}', saving as '{local}'."),
    }
    if !args.import_flags.contains(ImportFlags::DIRECT) {
        log_info!("Operating on image directory '{}'.", args.image_root);
    }
    if !args.import_flags.contains(ImportFlags::SYNC) {
        log_info!("File system synchronization on completion is off.");
    }
    Ok(fd)
}

/// The path of the source, unless it is standard input, and the name to use for it.
fn parse_names(
    argv: &[String],
    strip_suffixes: fn(&str) -> Result<String>,
) -> Result<(Option<&str>, Option<String>)> {
    let given = |i: usize| {
        argv.get(i)
            .map(String::as_str)
            .filter(|s| !empty_or_dash(s))
    };
    let path = given(1);
    if argv.len() >= 3 {
        return Ok((path, given(2).map(str::to_owned)));
    }
    let local = match path {
        Some(path) => {
            let l = path_extract_filename(path).map_err(|e| {
                log_error_errno!(e, "Failed to extract filename from path '{path}'")
            })?;
            Some(strip_suffixes(&l).map_err(|_e| {
                // Whatever it was, for upstream there is only one way to fail here.
                log_error_synthetic!(Errno::ENOMEM, "Out of memory.")
            })?)
        }
        None => None,
    };
    Ok((path, local))
}

fn verb_tar(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let (path, local) = parse_names(argv, tar_strip_suffixes)?;
    let normalized = normalize_local(args, local.as_deref())?;
    let fd = open_source(args, path, &normalized)?;

    let mut daemon = import_allocate_event_with_signals()?;
    let mut import = TarImport::new(&args.image_root);
    let flags = args.import_flags & ImportFlags::FLAGS_MASK_TAR;
    import
        .start(&mut daemon.event, on_input(), fd, &normalized, flags)
        .map_err(|e| log_error_errno!(e, "Failed to import image"))?;

    run_import(&mut App {
        daemon,
        import: Import::Tar(import),
    })
}

fn verb_raw(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let (path, local) = parse_names(argv, |l| Ok(raw_strip_suffixes(l)))?;
    let normalized = normalize_local(args, local.as_deref())?;
    let fd = open_source(args, path, &normalized)?;

    let mut daemon = import_allocate_event_with_signals()?;
    let mut import = RawImport::new(&args.image_root);
    let flags = args.import_flags & ImportFlags::FLAGS_MASK_RAW;
    let range = (args.offset, args.size_max);
    import
        .start(&mut daemon.event, on_input(), fd, &normalized, range, flags)
        .map_err(|e| log_error_errno!(e, "Failed to import image"))?;

    run_import(&mut App {
        daemon,
        import: Import::Raw(import),
    })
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
    option_long("direct", "", "Import directly to specified file"),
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
        "convert-qcow2",
        "BOOL",
        "Controls whether to convert QCOW2 images to regular disk images",
    ),
    option_long(
        "sync",
        "BOOL",
        "Controls whether to sync() before completing",
    ),
    option_long(
        "zero-fill",
        "BOOL",
        "Controls whether to fill up the destination range with zeroes",
    ),
    option_long("offset", "BYTES", "Offset to seek to in destination"),
    option_long(
        "size-max",
        "BYTES",
        "Maximum number of bytes to write to destination",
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
            names: &["systemd-import"],
            abstract_: "Import disk images.",
            ..CommandDescription::EMPTY
        }),
        verb(
            verb_tar,
            "tar",
            &["FILE [NAME]"],
            2,
            3,
            VerbFlags::empty(),
            "Import a TAR image",
        ),
        verb(
            verb_raw,
            "raw",
            &["FILE [NAME]"],
            2,
            3,
            VerbFlags::empty(),
            "Import a RAW image",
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

/// File sizes are signed in the kernel.
fn file_size_valid(l: u64) -> bool {
    i64::try_from(l).is_ok()
}

fn set_flag(args: &mut Args, flag: ImportFlags, option: &str, arg: &str) -> Result {
    args.import_flags
        .set(flag, parse_boolean_argument(option, Some(arg))?);
    Ok(())
}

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
            "force" => args.import_flags |= ImportFlags::FORCE,
            "image-root" => image_root = parse_path_argument(arg, false)?,
            "read-only" => args.import_flags |= ImportFlags::READ_ONLY,
            "direct" => args.import_flags |= ImportFlags::DIRECT,
            "btrfs-subvol" => set_flag(args, ImportFlags::BTRFS_SUBVOL, "--btrfs-subvol=", arg)?,
            "btrfs-quota" => set_flag(args, ImportFlags::BTRFS_QUOTA, "--btrfs-quota=", arg)?,
            "convert-qcow2" => set_flag(args, ImportFlags::CONVERT_QCOW2, "--convert-qcow2=", arg)?,
            "sync" => set_flag(args, ImportFlags::SYNC, "--sync=", arg)?,
            "zero-fill" => set_flag(args, ImportFlags::ZERO_FILL, "--zero-fill=", arg)?,
            "offset" => {
                let u = safe_atou64(arg).map_err(|e| {
                    log_error_synthetic!(e, "Failed to parse --offset= argument: {arg}")
                })?;
                if !file_size_valid(u) {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Argument to --offset= switch too large: {arg}"
                    ));
                }
                args.offset = Some(u);
            }
            "size-max" => {
                let u = parse_size(arg, 1024).map_err(|e| {
                    log_error_synthetic!(e, "Failed to parse --size-max= argument: {arg}")
                })?;
                if !file_size_valid(u) {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Argument to --size-max= switch too large: {arg}"
                    ));
                }
                args.size_max = Some(u);
            }
            "class" => {
                args.class = ImageClass::from_string(arg).ok_or_else(|| {
                    log_error_synthetic!(Errno::EINVAL, "Failed to parse --class= argument: {arg}")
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

    if let (Some(offset), Some(size_max)) = (args.offset, args.size_max)
        && !offset.checked_add(size_max).is_some_and(file_size_valid)
    {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "File offset und maximum size out of range."
        ));
    }
    if args.offset.is_some() && !args.import_flags.contains(ImportFlags::DIRECT) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "File offset only supported in --direct mode."
        ));
    }
    if args.import_flags.contains(ImportFlags::ZERO_FILL)
        && (args.offset.is_none() || args.size_max.is_none())
    {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Zero filling only supported if both --offset= and --size-max= are specified."
        ));
    }

    args.image_root = match image_root {
        Some(root) => root,
        None => {
            let scope = args.runtime_scope.unwrap_or(RuntimeScope::System);
            image_root_pick(scope, args.class, false)
                .map_err(|e| log_error_errno!(e, "Failed to pick image root"))?
        }
    };
    if args.runtime_scope == Some(RuntimeScope::User) {
        args.import_flags |= ImportFlags::FOREIGN_UID;
    }
    Ok(Some(opts.args()))
}

/// Low-level settings that can be set for systemd-importd, too, which passes its environment on.
fn parse_env(args: &mut Args) {
    for (name, flag) in [
        ("SYSTEMD_IMPORT_BTRFS_SUBVOL", ImportFlags::BTRFS_SUBVOL),
        ("SYSTEMD_IMPORT_BTRFS_QUOTA", ImportFlags::BTRFS_QUOTA),
        ("SYSTEMD_IMPORT_SYNC", ImportFlags::SYNC),
    ] {
        match getenv_bool(name) {
            Ok(b) => args.import_flags.set(flag, b),
            Err(Errno::ENXIO) => {}
            Err(e) => {
                log_warning_errno!(e, "Failed to parse ${name}");
            }
        }
    }
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    setlocale_from_environment();
    log_setup();

    let mut args = Args {
        image_root: String::new(),
        import_flags: ImportFlags::BTRFS_SUBVOL
            | ImportFlags::BTRFS_QUOTA
            | ImportFlags::CONVERT_QCOW2
            | ImportFlags::SYNC,
        offset: None,
        size_max: None,
        class: ImageClass::Machine,
        runtime_scope: None,
    };
    parse_env(&mut args);
    let Some(argv) = parse_argv(argv, &mut args)? else {
        return Ok(0);
    };

    let _ = ignore_signals(&[libc::SIGPIPE]);

    CLI.dispatch_verb(&argv, &mut args)
}

fn main() -> ExitCode {
    main_function(run)
}
