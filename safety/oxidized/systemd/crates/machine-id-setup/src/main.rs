//! systemd-machine-id-setup: `src/machine-id-setup/machine-id-setup-main.c`

#[macro_use(println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    suggested: "libcrypto.so.4", "libcryptsetup.so.12";
}

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::id128::{Id128, id128_get_machine};
use sd_basic::image_policy::{ImagePolicy, parse_image_policy_argument};
use sd_basic::machine_id_setup::{MachineIdSetupFlags, machine_id_commit, machine_id_setup};
use sd_basic::{Errno, Result, log_error_errno};
use sd_dissect::dissect_image::{DissectImageFlags, mount_image_privately_interactively};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option_group, option_long};
use sd_shared::parse_argument::parse_path_argument;
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

struct Args {
    root: Option<String>,
    image: Option<String>,
    image_policy: Option<ImagePolicy>,
    commit: bool,
    print: bool,
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-machine-id-setup"],
    abstract_: "Initialize /etc/machine-id from a random source.",
    man_pages: &["systemd-machine-id-setup(1)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    option_group("Commands"),
    HELP,
    VERSION,
    option_long("commit", "", "Commit transient ID"),
    option_group("Options"),
    option_long("root", "PATH", "Operate on an alternate filesystem root"),
    option_long("image", "PATH", "Operate on disk image as filesystem root"),
    option_long(
        "image-policy",
        "POLICY",
        "Specify disk image dissection policy",
    ),
    option_long("print", "", "Print used machine ID"),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut args = Args {
        root: None,
        image: None,
        image_policy: None,
        commit: false,
        print: false,
    };
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "commit" => args.commit = true,
            "root" => args.root = parse_path_argument(opts.arg(), true)?,
            "image" => args.image = parse_path_argument(opts.arg(), false)?,
            "image-policy" => args.image_policy = Some(parse_image_policy_argument(opts.arg())?),
            "print" => args.print = true,
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }
    if opts.n_args() > 0 {
        return Err(log_error_synthetic!(Errno::EINVAL, "Extraneous arguments"));
    }
    if args.image.is_some() && args.root.is_some() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Please specify either --root= or --image=, the combination of both is not supported."
        ));
    }
    Ok(Some(args))
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let Some(mut args) = parse_argv(argv)? else {
        return Ok(0);
    };

    let mut _loop_device = None;
    if let Some(image) = &args.image {
        let flags = DissectImageFlags::REQUIRE_ROOT
            | DissectImageFlags::VALIDATE_OS
            | DissectImageFlags::RELAX_VAR_CHECK
            | DissectImageFlags::FSCK
            | DissectImageFlags::GROWFS
            | DissectImageFlags::ALLOW_USERSPACE_VERITY;
        let (mounted_dir, _, device) =
            mount_image_privately_interactively(image, args.image_policy.as_ref(), flags)?;
        args.root = Some(mounted_dir);
        _loop_device = Some(device);
    }

    let root = args.root.as_deref();
    let id = if args.commit {
        machine_id_commit(root)?;
        id128_get_machine(root)
            .map_err(|e| log_error_errno!(e, "Failed to read machine ID back"))?
    } else if id128_get_machine(root) == Err(Errno::ENOPKG) {
        // Left like this on purpose, for the first boot.
        if args.print {
            println!("uninitialized");
        }
        return Ok(0);
    } else {
        machine_id_setup(root, Id128::NULL, MachineIdSetupFlags::empty())?
    };
    if args.print {
        println!("{id}");
    }
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
