//! `src/kernel-install/60-ukify.install.in`: a plugin of kernel-install that has ukify make an image of the kernel that is installed.
//!
//! Upstream loads ukify into this plugin as a module of Python. Here it is a program like others: the one that `$KERNEL_INSTALL_UKIFY` names,
//! or the first in `$PATH`. So it can be replaced, by upstream's as well.

sd_basic::link_shared_library!();

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use sd_basic::build::{GIT_VERSION, PROJECT_VERSION};
use sd_basic::virt::in_container;
use sd_basic::{eprintln, println};
use sd_shared::main_func::main_function_with_positive_failure;
use ukify::python::{self, repr, repr_os};
use ukify::{Error, Result, sets_cmdline};

const PROG: &str = "60-ukify.install";

const HELP: &str = "usage: 60-ukify.install COMMAND KERNEL_VERSION ENTRY_DIR KERNEL_IMAGE INITRD…

kernel-install plugin to build a Unified Kernel Image

positional arguments:
  COMMAND         The action to perform. Only 'add' is supported.
  KERNEL_VERSION  Kernel version string
  ENTRY_DIR       Type#1 entry directory (ignored)
  KERNEL_IMAGE    Kernel binary
  INITRD…         Initrd files

options:
  -h, --help      show this help message and exit
  --version       show program's version number and exit";

fn variable(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

fn is_verbose() -> bool {
    variable("KERNEL_INSTALL_VERBOSE")
        .and_then(|v| python::int(v.to_str()?, 10))
        .is_some_and(|n| n > 0)
}

macro_rules! log {
    ($($arg:tt)*) => {
        if is_verbose() {
            println!($($arg)*);
        }
    };
}

fn mandatory_variable(name: &str) -> Result<OsString> {
    variable(name).ok_or_else(|| {
        let message = format!("${name} must be set in the environment");
        Error::other("KeyError", repr(&message))
    })
}

struct Args {
    kernel_version: OsString,
    kernel_image: Option<PathBuf>,
    initrds: Vec<PathBuf>,
}

/// None if there is nothing to do.
fn parse_args(args: Vec<OsString>) -> Result<Option<Args>> {
    let mut words = Vec::new();
    let mut unknown = Vec::new();
    let mut args = args.into_iter().skip(1);
    for arg in args.by_ref() {
        match arg.as_bytes() {
            b"--" => break,
            b"-h" | b"--help" => {
                println!("{HELP}");
                return Ok(None);
            }
            b"--version" => {
                println!("systemd {PROJECT_VERSION} ({GIT_VERSION})");
                return Ok(None);
            }
            [b'-', _, ..] => unknown.push(arg),
            _ => words.push(arg),
        }
    }
    words.extend(args);
    let missing: Vec<_> = ["COMMAND", "KERNEL_VERSION"]
        .into_iter()
        .skip(words.len())
        .collect();
    if !missing.is_empty() {
        return Err(Error::usage(format!(
            "{PROG}: error: the following arguments are required: {}",
            missing.join(", ")
        )));
    }
    if !unknown.is_empty() {
        let unknown = unknown.join(OsStr::new(" "));
        return Err(Error::usage(format!(
            "{PROG}: error: unrecognized arguments: {}",
            unknown.to_string_lossy()
        )));
    }
    let mut words = words.into_iter();
    let (command, version) = (words.next(), words.next());
    if command.is_none_or(|c| c != "add") {
        return Ok(None);
    }
    // The directory for entries does not matter here.
    Ok(Some(Args {
        kernel_version: version.unwrap_or_default(),
        kernel_image: words.nth(1).map(python::path),
        initrds: words.map(python::path).collect(),
    }))
}

fn we_are_wanted() -> bool {
    if variable("KERNEL_INSTALL_IMAGE_TYPE").is_some_and(|t| t == "uki") {
        log!("The image being installed is already a UKI, quitting.");
        return false;
    }
    let layout = variable("KERNEL_INSTALL_LAYOUT");
    if layout.as_ref().is_none_or(|l| l != "uki") {
        let shown = layout.map_or_else(|| "None".into(), |l| repr_os(&l));
        log!("KERNEL_INSTALL_LAYOUT={shown}, quitting.");
        return false;
    }
    let generator = variable("KERNEL_INSTALL_UKI_GENERATOR").filter(|g| !g.is_empty());
    if let Some(generator) = generator.filter(|g| g != "ukify") {
        log!(
            "KERNEL_INSTALL_UKI_GENERATOR={}, quitting.",
            repr_os(&generator)
        );
        return false;
    }
    log!("KERNEL_INSTALL_LAYOUT and KERNEL_INSTALL_UKI_GENERATOR are good");
    true
}

/// `$KERNEL_INSTALL_CONF_ROOT` takes the place of all directories.
fn find_file(name: &Path, directories: &[&str]) -> Option<PathBuf> {
    let root = variable("KERNEL_INSTALL_CONF_ROOT").filter(|r| !r.is_empty());
    let directories = match &root {
        Some(root) => vec![Path::new(root)],
        None => directories.iter().map(Path::new).collect(),
    };
    directories
        .into_iter()
        .map(|d| python::path(d.join(name)))
        .find(|p| p.exists())
}

const CONFIG_DIRS: [&str; 2] = ["/etc/kernel", "/usr/lib/kernel"];

/// 90-loaderentry.install does the same, keep them in sync.
fn find_devicetree(kernel_version: &OsStr) -> Result<Option<PathBuf>> {
    let Some(config) = find_file(Path::new("devicetree"), &CONFIG_DIRS) else {
        return Ok(None);
    };
    let text = python::read_text(&config)?;
    let name = python::strip(&text);
    if name.is_empty() {
        let config = repr_os(config.as_os_str());
        return Err(Error::value(format!("{config} is empty")));
    }
    let version = kernel_version.to_string_lossy();
    let directories = [
        format!("/usr/lib/firmware/{version}/device-tree"),
        format!("/usr/lib/linux-image-{version}"),
        format!("/usr/lib/modules/{version}/dtb"),
    ];
    find_file(Path::new(name), &directories.each_ref().map(String::as_str))
        .map(Some)
        .ok_or_else(|| {
            let message = format!("DeviceTree file {name} not found");
            Error::other("FileNotFoundError", message)
        })
}

/// The options in /etc/kernel/cmdline, without lines that are comments
fn options_from_file(text: &str) -> Vec<String> {
    python::splitlines(text, false)
        .into_iter()
        .filter(|l| !l.starts_with('#'))
        .flat_map(python::split)
        .map(ToOwned::to_owned)
        .collect()
}

/// Those of the running kernel, without what the boot loader has added
fn options_from_proc(text: &str) -> Vec<String> {
    python::split(text)
        .filter(|o| !o.starts_with("BOOT_IMAGE=") && !o.starts_with("initrd="))
        .map(ToOwned::to_owned)
        .collect()
}

fn kernel_cmdline() -> Result<String> {
    let mut options = if let Some(path) = find_file(Path::new("cmdline"), &CONFIG_DIRS) {
        options_from_file(&python::read_text(&path)?)
    } else if variable("KERNEL_INSTALL_CONF_ROOT").is_some_and(|r| !r.is_empty()) || in_container()
    {
        // The command line in /proc belongs to the host then, whose root file system has no place in the image.
        Vec::new()
    } else {
        options_from_proc(&python::read_text(Path::new("/proc/cmdline"))?)
    };

    // If the entries are named after the machine ID, the system keeps it in the initrd and after a factory reset.
    let machine_id = mandatory_variable("KERNEL_INSTALL_MACHINE_ID")?;
    if mandatory_variable("KERNEL_INSTALL_ENTRY_TOKEN")? == machine_id
        && !options.iter().any(|o| o.starts_with("systemd.machine_id="))
    {
        options.push(format!(
            "systemd.machine_id={}",
            machine_id.to_string_lossy()
        ));
    }
    // With a space in front an @ stands for no file.
    Ok(format!(" {}", options.join(" ")))
}

fn staged(directory: &Path, prefix: &str) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().as_bytes().starts_with(prefix.as_bytes()))
        .map(|e| e.path())
        .collect();
    files.sort();
    files
}

fn option(name: &str, value: impl AsRef<OsStr>) -> OsString {
    let mut s = OsString::from(format!("--{name}="));
    s.push(value);
    s
}

fn call_ukify(args: &Args, staging_area: &Path) -> Result<u8> {
    let config = find_file(
        Path::new("uki.conf"),
        &[
            "/etc/kernel",
            "/run/kernel",
            "/usr/local/lib/kernel",
            "/usr/lib/kernel",
        ],
    );
    // 90-uki-copy.install wants this name.
    let output = staging_area.join("uki.efi");
    let program = variable("KERNEL_INSTALL_UKIFY").filter(|u| !u.is_empty());

    let mut command = Command::new(program.as_deref().unwrap_or(OsStr::new("ukify")));
    command.arg("build");
    command.args(config.iter().map(|c| option("config", c)));
    command.arg(option("uname", &args.kernel_version));
    command.args(args.kernel_image.iter().map(|k| option("linux", k)));
    // In the order of 90-loaderentry.install
    let initrds = staged(staging_area, "microcode")
        .into_iter()
        .chain(args.initrds.iter().cloned())
        .chain(staged(staging_area, "initrd"));
    command.args(initrds.map(|i| option("initrd", i)));
    command.arg(option("output", &output));
    if let Some(devicetree) = find_devicetree(&args.kernel_version)? {
        command.arg(option("devicetree", devicetree));
    }
    if let Some(stub) = variable("KERNEL_INSTALL_BOOT_STUB").filter(|s| !s.is_empty()) {
        command.arg(option("stub", stub));
    }
    if !sets_cmdline(config.as_deref()) {
        command.arg(option("cmdline", kernel_cmdline()?));
    }
    let status = command
        .status()
        .map_err(|e| Error::io(&e, Path::new(command.get_program())))?;
    if status.success() {
        log!("{} has been created", output.display());
    }
    Ok(status
        .code()
        .and_then(|c| u8::try_from(c).ok())
        .unwrap_or(1))
}

fn run(args: Vec<OsString>) -> Result<u8> {
    let Some(args) = parse_args(args)? else {
        return Ok(0);
    };
    let staging_area = python::path(mandatory_variable("KERNEL_INSTALL_STAGING_AREA")?);
    File::open(&staging_area).map_err(|e| Error::io(&e, &staging_area))?;
    mandatory_variable("KERNEL_INSTALL_ENTRY_TOKEN")?;
    mandatory_variable("KERNEL_INSTALL_MACHINE_ID")?;
    if we_are_wanted() {
        call_ukify(&args, &staging_area)
    } else {
        Ok(0)
    }
}

fn main() -> ExitCode {
    main_function_with_positive_failure(|args| {
        Ok(match run(args) {
            Ok(status) => status.into(),
            Err(e) => {
                eprintln!("{e}");
                e.exit_status().into()
            }
        })
    })
}

/// `src/kernel-install/test-ukify-install.py`
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cmdline() {
        assert_eq!(
            options_from_proc("BOOT_IMAGE=/vmlinuz initrd=/initrd root=fake quiet\n"),
            ["root=fake", "quiet"]
        );
        assert_eq!(
            options_from_file("root=conf\n# ignored\nquiet splash\n"),
            ["root=conf", "quiet", "splash"]
        );
        assert!(options_from_file("").is_empty());
    }
}
