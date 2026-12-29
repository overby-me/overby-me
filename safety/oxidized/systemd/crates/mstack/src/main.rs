//! systemd-mstack, and as `mount.mstack` a helper of mount(8): `src/mstack/mstack-tool.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    suggested: "libcrypto.so.4", "libcryptsetup.so.12";
}

use std::ffi::OsString;
use std::os::fd::AsFd;
use std::process::ExitCode;

use nix::mount::MntFlags;
use sd_basic::chase::{ChaseFlags, chase};
use sd_basic::errno::errno_of;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fd_util::{AT_FDCWD, fd_get_path};
use sd_basic::image_policy::{ImagePolicy, parse_image_policy_argument};
use sd_basic::mount_util::umount_recursive;
use sd_basic::mountpoint_util::is_mount_point_at;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno, log_error_errno_field};
use sd_dissect::dissect_image::{ImageFilter, image_filter_parse};
use sd_dissect::mstack::{MStackFlags, mstack_apply, mstack_load};
use sd_shared::format_table::{Cell, Table, TableErsatz};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{
    HELP, INTROSPECT_CLI, JSON, NO_LEGEND, NO_PAGER, Opt, VERSION, option, option_group,
    option_long, option_namespace, option_short,
};
use sd_shared::pager::PagerFlags;
use sd_shared::parse_argument::{parse_json_argument, parse_path_argument};
use sd_shared::verbs::{Cli, CommandDescription, command, invoked_as};
use sd_varlink::json::FormatFlags;

const NAMESPACE_MSTACK: &str = "systemd-mstack";
const NAMESPACE_MOUNT: &str = "mount.mstack";

const OPTIONS: &[Opt] = &[
    option_namespace(NAMESPACE_MSTACK),
    option_group("Commands"),
    HELP,
    VERSION,
    option(
        "m",
        "mount",
        "",
        "Mount the mstack to the specified directory",
    ),
    option_short("M", "", "Shortcut for --mount --mkdir"),
    option(
        "u",
        "umount",
        "",
        "Unmount the image from the specified directory",
    ),
    option_short("U", "", "Shortcut for --umount --rmdir"),
    option_group("Options"),
    option("r", "read-only", "", "Mount read-only"),
    option_long(
        "mkdir",
        "",
        "Make mount directory before mounting, if missing",
    ),
    option_long("rmdir", "", "Remove mount directory after unmounting"),
    option_long("image-policy", "POLICY", "Specify image dissection policy"),
    option_long("image-filter", "FILTER", "Specify image dissection filter"),
    NO_PAGER,
    NO_LEGEND,
    JSON,
    INTROSPECT_CLI,
    option_namespace(NAMESPACE_MOUNT),
    option_short("f", "", ""),
    option_short("o", "OPTIONS", ""),
    option_short("t", "TYPE", ""),
    // Sloppy mount options, no mtab, and verbose
    option_short("s", "", ""),
    option_short("n", "", ""),
    option_short("v", "", ""),
    // A namespace to mount in
    option_short("N", "NAMESPACE", ""),
];

static CLI: Cli<()> = Cli {
    items: &[
        command(CommandDescription {
            names: &["systemd-mstack"],
            abstract_: "Inspect or apply mount stack.",
            argspec: &["WHAT", "--mount WHAT WHERE", "--umount WHERE"],
            man_pages: &["systemd-mstack(1)"],
            option_namespace: Some(NAMESPACE_MSTACK),
            ..CommandDescription::EMPTY
        }),
        command(CommandDescription {
            names: &["mount.mstack"],
            abstract_: "External helper for mount.8 to mount mount stacks.",
            man_pages: &["systemd-mstack(1)"],
            option_namespace: Some(NAMESPACE_MOUNT),
            ..CommandDescription::EMPTY
        }),
    ],
    options: OPTIONS,
};

#[derive(Clone, Copy)]
enum Action {
    Inspect,
    Mount,
    Umount,
}

struct Args {
    action: Action,
    what: Option<String>,
    where_: Option<String>,
    json_format_flags: FormatFlags,
    pager_flags: PagerFlags,
    legend: bool,
    mstack_flags: MStackFlags,
    rmdir: bool,
    image_policy: Option<ImagePolicy>,
    image_filter: Option<ImageFilter>,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            action: Action::Inspect,
            what: None,
            where_: None,
            json_format_flags: FormatFlags::OFF,
            pager_flags: PagerFlags::empty(),
            legend: true,
            mstack_flags: MStackFlags::empty(),
            rmdir: false,
            image_policy: None,
            image_filter: None,
        }
    }
}

/// Whether to go on.
fn parse_argv(argv: Vec<OsString>, args: &mut Args) -> Result<bool> {
    let mut opts = CLI.option_parser(argv).namespace(NAMESPACE_MSTACK);
    while let Some(option) = opts.option_parse()? {
        match option {
            "mount" => args.action = Action::Mount,
            "M" => {
                args.action = Action::Mount;
                args.mstack_flags |= MStackFlags::MKDIR;
            }
            "umount" => args.action = Action::Umount,
            "U" => {
                args.action = Action::Umount;
                args.rmdir = true;
            }
            "read-only" => args.mstack_flags |= MStackFlags::RDONLY,
            "mkdir" => args.mstack_flags |= MStackFlags::MKDIR,
            "rmdir" => args.rmdir = true,
            "image-policy" => {
                args.image_policy = Some(parse_image_policy_argument(opts.arg())?);
            }
            "image-filter" => {
                args.image_filter = image_filter_parse(opts.arg()).map_err(|e| {
                    log_error_errno_field!(
                        e,
                        "Failed to parse image filter expression: {}",
                        opts.arg()
                    )
                })?;
            }
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "no-legend" => args.legend = false,
            "json" => match parse_json_argument(opts.arg())? {
                Some(flags) => args.json_format_flags = flags,
                None => return Ok(false),
            },
            "help" => {
                CLI.command_print_help(Some(args.pager_flags))?;
                return Ok(false);
            }
            "version" => {
                sd_shared::build::version();
                return Ok(false);
            }
            _ => {
                CLI.introspect_cli(args.json_format_flags)?;
                return Ok(false);
            }
        }
    }

    let positional = opts.args();
    let count = |n: usize, message: &str| {
        if positional.len() != n {
            return Err(log_error_synthetic!(Errno::EINVAL, "{message}"));
        }
        Ok(())
    };
    match args.action {
        Action::Inspect => {
            count(1, "Expected one argument.")?;
            args.what = parse_path_argument(&positional[0], false)?;
        }
        Action::Mount => {
            count(2, "Expected two arguments.")?;
            args.what = parse_path_argument(&positional[0], false)?;
            args.where_ = parse_path_argument(&positional[1], false)?;
        }
        Action::Umount => {
            count(1, "Expected one argument.")?;
            args.where_ = parse_path_argument(&positional[0], false)?;
        }
    }
    Ok(true)
}

/// Whether to go on.
fn parse_argv_as_mount_helper(argv: Vec<OsString>, args: &mut Args) -> Result<bool> {
    let (mut mount_options, mut fake) = (None, false);
    let mut opts = CLI.option_parser(argv).namespace(NAMESPACE_MOUNT);
    while let Some(option) = opts.option_parse()? {
        match option {
            "f" => fake = true,
            "o" => mount_options = Some(opts.arg().to_owned()),
            "t" => {
                if opts.arg() != "mstack" {
                    log_debug!("Unexpected file system type '{}', ignoring.", opts.arg());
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
    let [what, where_] = positional.as_slice() else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Expected an image file path and target directory as arguments."
        ));
    };

    let mut p = mount_options.as_deref();
    while let Some(word) = extract_first_word(&mut p, Some(","), ExtractFlags::KEEP_QUOTE)
        .map_err(|e| log_error_errno!(e, "Failed to extract mount option"))?
    {
        match word.as_str() {
            "ro" => args.mstack_flags |= MStackFlags::RDONLY,
            "rw" => args.mstack_flags -= MStackFlags::RDONLY,
            _ => {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Unknown mount option '{word}'."
                ));
            }
        }
    }
    if fake {
        return Ok(false);
    }

    args.what = parse_path_argument(what, false)?;
    args.where_ = parse_path_argument(where_, false)?;
    args.action = Action::Mount;
    Ok(true)
}

fn inspect_mstack(args: &Args) -> Result {
    let what = args.what.as_deref();
    let mstack = mstack_load(what, AT_FDCWD).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to load .mstack/ directory '{}'",
            what.unwrap_or("(null)")
        )
    })?;

    let mut t = Table::new(&["type", "name", "image", "what", "where", "sort"]);
    t.set_ersatz_string(TableErsatz::Dash);
    for (i, m) in mstack.mounts.iter().enumerate() {
        let w = fd_get_path(m.what_fd.as_fd())
            .map_err(|e| log_error_errno!(e, "Failed to get path of what file descriptor"))?;
        // Next to a root all others are for /usr/.
        let default = match mstack.root_mount {
            Some(root) if root != i => "/usr",
            _ => "/",
        };
        t.add_many([
            Cell::string(m.mount_type.as_str()),
            Cell::string(m.what.as_str()),
            Cell::string(m.image_type.as_str()),
            Cell::path(w),
            Cell::path(m.r#where.as_deref().unwrap_or(default)),
            Cell::opt_string(m.sort_key.as_deref()),
        ]);
    }
    t.print_with_pager(args.json_format_flags, args.pager_flags, args.legend)
}

fn mount_mstack(args: &Args) -> Result {
    let what = args.what.as_deref();
    mstack_apply(
        what,
        AT_FDCWD,
        args.where_.as_deref(),
        None,
        None,
        None,
        args.image_policy.as_ref(),
        args.image_filter.as_ref(),
        args.mstack_flags,
    )
    .map(drop)
    .map_err(|e| {
        log_error_errno!(
            e,
            "Failed to apply .mstack/ directory '{}'",
            what.unwrap_or("(null)")
        )
    })
}

fn umount_mstack(args: &Args) -> Result {
    let where_ = args.where_.as_deref().unwrap_or_default();
    let c = match chase(where_, None, ChaseFlags::MUST_BE_DIRECTORY) {
        Err(Errno::ENOTDIR) => {
            return Err(log_error_synthetic!(
                Errno::ENOTDIR,
                "'{where_}' is not a directory"
            ));
        }
        r => r.map_err(|e| log_error_errno!(e, "Failed to resolve path '{where_}'"))?,
    };
    let canonical = c.path.clone();
    let fd = c
        .into_fd()
        .map_err(|e| log_error_errno!(e, "Failed to resolve path '{where_}'"))?;
    if !is_mount_point_at(fd.as_fd(), "", 0).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to determine whether '{canonical}' is a mount point"
        )
    })? {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "'{canonical}' is not a mount point"
        ));
    }
    // Else it would keep the mount busy.
    drop(fd);

    umount_recursive(&canonical, MntFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to unmount '{canonical}'"))?;
    if args.rmdir {
        std::fs::remove_dir(&canonical).map_err(|e| {
            log_error_errno!(
                errno_of(&e),
                "Failed to remove mount directory '{canonical}'"
            )
        })?;
    }
    Ok(())
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let mut args = Args::default();
    let go_on = if invoked_as().contains("mount.mstack") {
        parse_argv_as_mount_helper(argv, &mut args)?
    } else {
        parse_argv(argv, &mut args)?
    };
    if go_on {
        match args.action {
            Action::Inspect => inspect_mstack(&args),
            Action::Mount => mount_mstack(&args),
            Action::Umount => umount_mstack(&args),
        }?;
    }
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
