//! systemd-export: `src/import/export.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libarchive.so.13", "libselinux.so.1";
}

mod export_raw;
mod export_tar;

use std::ffi::OsString;
use std::os::fd::{AsFd, OwnedFd};
use std::process::ExitCode;
use std::rc::Rc;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use sd_basic::fd_util::fd_get_path;
use sd_basic::os_util::{ImageClass, image_name_is_valid};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::signal_util::ignore_signals;
use sd_basic::string_util::{empty_or_dash, strna};
use sd_basic::terminal_util::isatty_safe;
use sd_basic::{Errno, Result, log_error_errno, log_error_errno_field, log_info};
use sd_compress::{Compression, compression_from_filename, compression_from_string_harder};
use sd_daemon_shared::daemon::event_loop;
use sd_daemon_shared::{Daemon, application};
use sd_event::Handler;
use sd_machine_shared::discover_image::image_find;
use sd_shared::libarchive_util::setlocale_from_environment;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, SYSTEM, USER, VERSION, option_long};
use sd_shared::verbs::{Cli, CommandDescription, VERB_ANY, VerbFlags, command, verb};
use sd_varlink::json::FormatFlags;
use systemd_import::import_common::{ImportFlags, import_allocate_event_with_signals};

use crate::export_raw::RawExport;
use crate::export_tar::TarExport;

struct Args {
    import_flags: ImportFlags,
    compress: Option<Compression>,
    class: ImageClass,
    runtime_scope: Option<RuntimeScope>,
}

enum Export {
    Tar(TarExport),
    Raw(RawExport),
}

struct App {
    daemon: Daemon<App>,
    export: Export,
}

application!(App, daemon);

fn on_output() -> Handler<App> {
    Rc::new(|m: &mut App, _, _| {
        let r = match &mut m.export {
            Export::Tar(e) => e.process(),
            Export::Raw(e) => e.process(),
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

/// Runs the export. The exit code of the event loop is the errno of what went wrong, or 0.
fn run_export(m: &mut App) -> Result<i32> {
    let r = event_loop(m).map_err(|e| log_error_errno!(e, "Failed to run event loop"))?;
    log_info!("Exiting.");
    if r == 0 {
        Ok(0)
    } else {
        Err(Errno::from_raw(r))
    }
}

/// An image by its name, or anything else as path.
fn find_source(args: &Args, local: &str) -> Result<String> {
    if !image_name_is_valid(local) {
        return Ok(local.to_owned());
    }
    match image_find(args.runtime_scope, args.class, local, None) {
        Ok(image) => Ok(image.path),
        Err(Errno::ENOENT) => Err(log_error_errno_field!(
            Errno::ENOENT,
            "Image {local} not found."
        )),
        Err(e) => Err(log_error_errno!(e, "Failed to look for image {local}")),
    }
}

/// Opens the file, or takes standard output. The format is what the name says, unless it was specified.
fn open_target(
    argv: &[String],
    args: &Args,
    local: &str,
    kind: &str,
) -> Result<(OwnedFd, Compression)> {
    let path = argv
        .get(2)
        .map(String::as_str)
        .filter(|p| !empty_or_dash(p));
    let compress = args
        .compress
        .unwrap_or_else(|| path.map_or(Compression::None, compression_from_filename));

    let (fd, pretty) = match path {
        Some(path) => {
            let flags = OFlag::O_WRONLY
                | OFlag::O_CREAT
                | OFlag::O_TRUNC
                | OFlag::O_CLOEXEC
                | OFlag::O_NOCTTY;
            let fd = open(path, flags, Mode::from_bits_truncate(0o666))
                .map_err(|e| log_error_errno!(e, "Failed to open {kind} image for export"))?;
            (fd, Some(path.to_owned()))
        }
        None => {
            let stdout = sd_basic::stdio::stdout();
            if kind == "tar" && isatty_safe(stdout.as_fd()) {
                return Err(log_error_synthetic!(
                    Errno::EBADF,
                    "Refusing to write archive to TTY."
                ));
            }
            let fd = stdout.as_fd().try_clone_to_owned().map_err(|e| {
                log_error_errno!(
                    sd_basic::errno::errno_of(&e),
                    "Failed to duplicate standard output"
                )
            })?;
            (fd, fd_get_path(stdout.as_fd()).ok())
        }
    };
    log_info!(
        "Exporting '{local}', saving to '{}' with compression '{compress}'.",
        strna(pretty.as_deref())
    );
    Ok((fd, compress))
}

fn verb_export_tar(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let local = find_source(args, &argv[1])?;
    let (fd, compress) = open_target(argv, args, &local, "tar")?;

    let mut daemon = import_allocate_event_with_signals()?;
    let mut export = TarExport::new();
    let flags = args.import_flags & ImportFlags::FLAGS_MASK_TAR;
    export
        .start(&mut daemon.event, on_output(), &local, fd, compress, flags)
        .map_err(|e| log_error_errno!(e, "Failed to export image"))?;

    run_export(&mut App {
        daemon,
        export: Export::Tar(export),
    })
}

fn verb_export_raw(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let local = find_source(args, &argv[1])?;
    let (fd, compress) = open_target(argv, args, &local, "raw")?;

    let mut daemon = import_allocate_event_with_signals()?;
    let mut export = RawExport::new();
    export
        .start(&mut daemon.event, on_output(), &local, fd, compress)
        .map_err(|e| log_error_errno!(e, "Failed to export image"))?;

    run_export(&mut App {
        daemon,
        export: Export::Raw(export),
    })
}

fn verb_help(_: &[String], _: usize, _: &mut Args) -> Result<i32> {
    CLI.command_print_help(None)
}

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option_long("format", "FORMAT", "Select format"),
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
            names: &["systemd-export"],
            abstract_: "Export disk images.",
            ..CommandDescription::EMPTY
        }),
        verb(
            verb_export_tar,
            "tar",
            &["NAME [FILE]"],
            2,
            3,
            VerbFlags::empty(),
            "Export a TAR image",
        ),
        verb(
            verb_export_raw,
            "raw",
            &["NAME [FILE]"],
            2,
            3,
            VerbFlags::empty(),
            "Export a RAW image",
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
    let mut opts = CLI.option_parser(argv);
    while let Some(option) = opts.option_parse()? {
        let arg = opts.optional_arg().unwrap_or_default();
        match option {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "format" => {
                let compress = compression_from_string_harder(arg)
                    .ok_or_else(|| log_error_synthetic!(Errno::EINVAL, "Unknown format: {arg}"))?;
                args.compress = Some(compress);
            }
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
    if args.runtime_scope == Some(RuntimeScope::User) {
        args.import_flags |= ImportFlags::FOREIGN_UID;
    }
    Ok(Some(opts.args()))
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    setlocale_from_environment();
    log_setup();

    let mut args = Args {
        import_flags: ImportFlags::empty(),
        compress: None,
        class: ImageClass::Machine,
        runtime_scope: None,
    };
    let Some(argv) = parse_argv(argv, &mut args)? else {
        return Ok(0);
    };

    let _ = ignore_signals(&[libc::SIGPIPE]);

    CLI.dispatch_verb(&argv, &mut args)
}

fn main() -> ExitCode {
    main_function(run)
}
