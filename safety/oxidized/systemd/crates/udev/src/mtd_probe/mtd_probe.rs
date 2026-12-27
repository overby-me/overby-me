//! mtd_probe: `src/udev/mtd_probe/mtd_probe.c`

#[macro_use(println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::os::fd::{AsFd, AsRawFd};
use std::process::ExitCode;

use nix::fcntl::OFlag;
use sd_basic::{Errno, Result, log_error_errno};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::main_function;
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION};
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

#[path = "../device_node.rs"]
mod device_node;
mod probe_smartmedia;

use device_node::open_device_node;
use probe_smartmedia::probe_smart_media;

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["mtd_probe"],
    abstract_: "Probe MTD devices.",
    argspec: &["/dev/mtdN"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[HELP, VERSION, INTROSPECT_CLI];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

const MTD_NANDFLASH: u8 = 4;

/// `struct mtd_info_user`
#[repr(C)]
#[derive(Default)]
struct MtdInfo {
    type_: u8,
    flags: u32,
    /// Total size of the MTD
    size: u32,
    erasesize: u32,
    writesize: u32,
    oobsize: u32,
    padding: u64,
}

nix::ioctl_read!(memgetinfo, b'M', 1, MtdInfo);

#[expect(
    clippy::unreachable,
    reason = "the parser knows no options but those that are declared"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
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
    let args = opts.args();
    let [device] = &args[..] else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Need exactly one DEVICE argument."
        ));
    };

    let Some(mtd_fd) = open_device_node(device, OFlag::empty())? else {
        return Ok(0);
    };
    let mut mtd_info = MtdInfo::default();
    // SAFETY: the kernel fills in the structure.
    unsafe { memgetinfo(mtd_fd.as_raw_fd(), &raw mut mtd_info) }
        .map_err(|e| log_error_errno!(e, "MEMGETINFO ioctl failed"))?;

    probe_smart_media(mtd_fd.as_fd(), &mtd_info)?;
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}

#[cfg(test)]
#[test]
fn layout() {
    assert_eq!(size_of::<MtdInfo>(), 32);
    assert_eq!(
        nix::request_code_read!(b'M', 1, size_of::<MtdInfo>()),
        0x80204d01
    );
}
