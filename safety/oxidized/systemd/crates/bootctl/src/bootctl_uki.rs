//! `src/bootctl/bootctl-uki.c`

use nix::fcntl::AT_FDCWD;
use sd_basic::{Result, log_error_errno};
use sd_boot_shared::kernel_image::{KernelImage, inspect_kernel};

use crate::Args;

fn inspect(path: &str) -> Result<KernelImage> {
    inspect_kernel(AT_FDCWD, path).map_err(|e| log_error_errno!(e, "Failed to inspect '{path}'"))
}

pub fn verb_kernel_identify(argv: &[String], _: usize, _: &mut Args) -> Result<i32> {
    println!("{}", inspect(&argv[1])?.kind.as_str());
    Ok(0)
}

pub fn verb_kernel_inspect(argv: &[String], _: usize, _: &mut Args) -> Result<i32> {
    let k = inspect(&argv[1])?;
    println!("Kernel Type: {}", k.kind.as_str());
    for (name, value) in [
        ("Cmdline", k.cmdline),
        ("Version", k.uname),
        ("OS", k.pretty_name),
    ] {
        if let Some(value) = value {
            println!("{name:>11}: {value}");
        }
    }
    Ok(0)
}
