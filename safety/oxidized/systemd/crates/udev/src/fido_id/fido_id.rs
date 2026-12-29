// SPDX-License-Identifier: LGPL-2.1-or-later

//! fido_id: `src/udev/fido_id/fido_id.c`
//!
//! Identifies FIDO CTAP1 ("U2F")/CTAP2 security tokens based on the usage declared in their report descriptor. Inspired
//! by Andrew Lutomirski's 'u2f-hidraw-policy.c'.

#[macro_use(println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::process::ExitCode;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use nix::unistd::read;
use sd_basic::path_util::path_join;
use sd_basic::{Errno, Result, log_error_errno};
use sd_device::{Device, log_device_debug, log_device_debug_errno_field, log_device_error_errno};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION};
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

mod fido_id_desc;
#[path = "../udev_parse_config.rs"]
mod udev_parse_config;

use fido_id_desc::is_fido_security_token_desc;
use udev_parse_config::udev_parse_config;

const HID_MAX_DESCRIPTOR_SIZE: usize = 4096;

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["fido_id"],
    abstract_: "Identify FIDO security tokens.",
    argspec: &["[SYSFS_PATH]"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[HELP, VERSION, INTROSPECT_CLI];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

fn device_from_environment() -> Result<Device> {
    let environ: Vec<Vec<u8>> = std::env::vars_os()
        .map(|(k, v)| [k.as_bytes(), b"=", v.as_bytes()].concat())
        .collect();
    Device::new_from_strv(&environ)
}

#[expect(
    clippy::unreachable,
    reason = "the parser knows no options but those that are declared"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    let _ = udev_parse_config();
    log_setup();

    let mut opts = CLI.option_parser(argv);
    if let Some(c) = opts.option_parse()? {
        return match c {
            "help" => CLI.command_print_help(None),
            "version" => {
                sd_shared::build::version();
                Ok(0)
            }
            "introspect-cli" => CLI.introspect_cli(FormatFlags::OFF),
            _ => unreachable!(),
        };
    }

    let device = match &opts.args()[..] {
        [] => device_from_environment()
            .map_err(|e| log_error_errno!(e, "Failed to get current device from environment"))?,
        [syspath] => Device::new_from_syspath(syspath)
            .map_err(|e| log_error_errno!(e, "Failed to get device from syspath {syspath}"))?,
        _ => {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Error: unexpected argument."
            ));
        }
    };

    let hid_device = device
        .parent()
        .map_err(|e| log_device_error_errno!(&device, e, "Failed to get parent HID device"))?;
    let desc_path = path_join(&[&hid_device.syspath(), "report_descriptor"]);
    let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NOCTTY;
    let fd = open(desc_path.as_str(), flags, Mode::empty()).map_err(|e| {
        log_device_error_errno!(
            &hid_device,
            e,
            "Failed to open report descriptor at '{desc_path}'"
        )
    })?;

    let mut desc = [0; HID_MAX_DESCRIPTOR_SIZE];
    let desc_len = read(&fd, &mut desc).map_err(|e| {
        log_device_error_errno!(
            &hid_device,
            e,
            "Failed to read report descriptor at '{desc_path}'"
        )
    })?;
    if desc_len == 0 {
        log_device_debug!(&hid_device, "Empty report descriptor at '{desc_path}'.");
        return Err(Errno::EINVAL);
    }

    let is_fido = is_fido_security_token_desc(&desc[..desc_len]).inspect_err(|e| {
        log_device_debug_errno_field!(
            &hid_device,
            e,
            "Failed to parse report descriptor at '{desc_path}'."
        );
    })?;
    if is_fido {
        println!("ID_FIDO_TOKEN=1");
        println!("ID_SECURITY_TOKEN=1");
    }
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
