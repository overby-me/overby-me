//! systemd-clonesetup: `src/clonesetup/clonesetup.c`

sd_basic::link_shared_library!();

mod clonesetup_ioctl;
mod clonesetup_util;

use std::ffi::OsString;
use std::process::ExitCode;

use nix::sys::stat::{Mode, umask};
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::log::LOG_WARNING;
use sd_basic::parse_util::parse_size;
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_full_errno_field, log_warning};
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, VERSION};
use sd_shared::verbs::{Cli, CommandDescription, VerbFlags, command, verb};
use sd_varlink::json::FormatFlags;

use crate::clonesetup_ioctl::{
    dm_clone_create_device, dm_clone_remove_device, dm_clone_remove_device_deferred,
    dm_clone_send_message,
};
use crate::clonesetup_util::validate_fields;

// dm-clone takes a power of two from 4K to 1G.
const CLONE_REGION_SIZE_DEFAULT_BYTES: u64 = 1 << 12;
const CLONE_REGION_SIZE_MIN_BYTES: u64 = 1 << 12;
const CLONE_REGION_SIZE_MAX_BYTES: u64 = 1 << 30;

/// The size of a region
fn parse_clone_options(options: &str) -> Result<u64> {
    let mut region_size_bytes = CLONE_REGION_SIZE_DEFAULT_BYTES;
    let mut p = Some(options);
    let flags = ExtractFlags::DONT_COALESCE_SEPARATORS;
    while let Some(word) = extract_first_word(&mut p, Some(","), flags)
        .map_err(|e| log_error_errno!(e, "Failed to parse clone options"))?
    {
        // For no options at all
        if word == "-" {
            continue;
        }
        let Some(val) = word.strip_prefix("region-size=") else {
            log_warning!("Unknown clone option '{word}', ignoring.");
            continue;
        };
        match parse_size(val, 1024) {
            Err(e) => {
                log_full_errno_field!(
                    LOG_WARNING,
                    e,
                    "Failed to parse region-size= value '{val}', using default."
                );
            }
            Ok(size)
                if size.is_power_of_two()
                    && (CLONE_REGION_SIZE_MIN_BYTES..=CLONE_REGION_SIZE_MAX_BYTES)
                        .contains(&size) =>
            {
                region_size_bytes = size;
            }
            Ok(_) => log_warning!(
                "region-size={val} must be a power of two between 4K and 1G, using default."
            ),
        }
    }
    Ok(region_size_bytes)
}

fn verb_add(argv: &[String], _: usize, _: &mut ()) -> Result<i32> {
    let [name, src, dst, meta] = [1, 2, 3, 4].map(|i| argv[i].as_str());
    let options = argv.get(5).map_or("", String::as_str);
    validate_fields(name, src, dst, meta, Some(options))?;
    log_debug!("verb_add {name} {src} {dst} {meta} opts={options}");

    let region_size_bytes = parse_clone_options(options)?;
    dm_clone_create_device(name, src, dst, meta, region_size_bytes)?;
    if let Err(e) = dm_clone_send_message(name, "enable_hydration") {
        let _ = dm_clone_remove_device_deferred(name);
        return Err(e);
    }
    Ok(0)
}

fn verb_remove(argv: &[String], _: usize, _: &mut ()) -> Result<i32> {
    let name = argv[1].as_str();
    match dm_clone_remove_device(name) {
        Err(Errno::EBUSY) => dm_clone_remove_device_deferred(name)?,
        r => r?,
    }
    Ok(0)
}

static CLI: Cli<()> = Cli {
    items: &[
        command(CommandDescription {
            names: &["systemd-clonesetup"],
            abstract_: "Add or remove a dm-clone device.",
            man_pages: &["systemd-clonesetup(8)"],
            ..CommandDescription::EMPTY
        }),
        verb(
            verb_add,
            "add",
            &["NAME SOURCE DEST METADATA [OPTIONS]"],
            5,
            6,
            VerbFlags::empty(),
            "Create a dm-clone device",
        ),
        verb(
            verb_remove,
            "remove",
            &["NAME"],
            2,
            2,
            VerbFlags::empty(),
            "Remove a dm-clone device",
        ),
    ],
    options: &[HELP, VERSION, INTROSPECT_CLI],
};

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    umask(Mode::from_bits_truncate(0o022));

    let n = argv.len();
    let mut parser = CLI.option_parser(argv);
    match parser.option_parse()? {
        None => {
            let mut args = parser.args();
            // C dispatches all arguments, the "--" as well, which the parser has moved to the front.
            if args.len() + 1 < n {
                args.insert(0, "--".into());
            }
            CLI.dispatch_verb(&args, &mut ())
        }
        Some("version") => {
            sd_shared::build::version();
            Ok(0)
        }
        Some("introspect-cli") => CLI.introspect_cli(FormatFlags::OFF),
        Some(_) => CLI.command_print_help(None),
    }
}

fn main() -> ExitCode {
    main_function(run)
}
