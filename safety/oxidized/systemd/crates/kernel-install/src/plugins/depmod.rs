//! `src/kernel-install/50-depmod.install`: makes the lists in which modules of the kernel are found, and removes them.

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitCode};

use kernel_install_plugin::{Result, argument, remove_files, variable, verbose};
use nix::unistd::{AccessFlags, access};
use sd_basic::path_util::find_executable;

/// What depmod writes
const FILES: [&str; 11] = [
    "modules.alias",
    "modules.alias.bin",
    "modules.builtin.bin",
    "modules.builtin.alias.bin",
    "modules.dep",
    "modules.dep.bin",
    "modules.devname",
    "modules.softdep",
    "modules.weakdep",
    "modules.symbols",
    "modules.symbols.bin",
];

fn run(args: &[OsString]) -> Result {
    let command = argument(args, 1)?;
    let version = argument(args, 2)?;
    if access("/lib/modules", AccessFlags::W_OK).is_err() {
        return Ok(());
    }
    let modules = Path::new("/lib/modules").join(version);
    let has_modules = modules.join("kernel").is_dir();

    if command == "add" {
        if !has_modules || find_executable("depmod").is_err() {
            return Ok(());
        }
        verbose!("+depmod -a {}", version.display());
        let _ = std::io::Write::flush(&mut sd_basic::stdio::stdout());
        let e = Command::new("depmod").arg("-a").arg(version).exec();
        return Err(format!("depmod: {e}"));
    }
    if command == "remove" {
        if variable("KERNEL_INSTALL_BOOT_ENTRY_TYPE").is_some() && has_modules {
            verbose!(
                "Multiple entry types may exist, not removing modules.dep or associated files."
            );
            return Ok(());
        }
        verbose!(
            "Removing {}/modules.dep and associated files",
            modules.display()
        );
        return remove_files(FILES.map(|f| modules.join(f)));
    }
    Ok(())
}

fn main() -> ExitCode {
    kernel_install_plugin::main(run)
}
