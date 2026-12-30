//! `src/kernel-install/90-uki-copy.install`: puts a unified kernel image into the boot partition, where it is an entry of type #2.

sd_basic::link_shared_library!();

use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use kernel_install_plugin::{
    Result, argument, basename, chown_root, concat, entry_name, find, install_file, is_verbose,
    remove_files, tries, variable, verbose, with_suffix,
};
use sd_basic::errno::{errno_of, strerror};
use sd_basic::rm_rf::{RemoveFlags, rm_rf};

fn make_directory(dir: &Path) -> Result {
    fs::create_dir_all(dir).map_err(|e| {
        format!(
            "mkdir: cannot create directory '{}': {}",
            dir.display(),
            strerror(errno_of(&e))
        )
    })
}

/// Those of the same kernel with a counter of attempts to boot it
fn counted(dir: &Path, name: &OsStr) -> Vec<PathBuf> {
    find(dir, &concat(&[name, OsStr::new("+")]), ".efi")
}

fn remove(dir: &Path, name: &OsStr) -> Result {
    if variable("KERNEL_INSTALL_BOOT_ENTRY_TYPE").is_some_and(|t| t == "type1") {
        verbose!("BOOT_ENTRY_TYPE=type1, not removing UKI related.");
        return Ok(());
    }
    verbose!(
        "Removing {}/{}*.efi and extras",
        dir.display(),
        name.display()
    );
    let image = concat(&[dir.as_os_str(), "/".as_ref(), name, ".efi".as_ref()]);
    let extra = with_suffix(Path::new(&image), ".extra.d");
    let removed = remove_files(
        [PathBuf::from(&image)]
            .into_iter()
            .chain(counted(dir, name)),
    );
    if let Some(path) = extra.to_str()
        && extra.symlink_metadata().is_ok()
    {
        rm_rf(path, RemoveFlags::ROOT | RemoveFlags::PHYSICAL)
            .map_err(|e| format!("rm: cannot remove '{}': {}", extra.display(), strerror(e)))?;
    }
    removed
}

/// Takes the place of images of the same kernel, whether these had a counter or not.
fn count_tries(dir: &Path, name: &OsStr, tries: &OsStr) -> Result<PathBuf> {
    let old = dir.join(concat(&[name, ".efi".as_ref()]));
    if old.is_file() {
        if is_verbose() {
            sd_basic::eprintln!(
                "Removing previous UKI '{}' without boot counting.",
                old.display()
            );
        }
        remove_files([old])?;
    }
    for image in counted(dir, name) {
        if is_verbose() {
            sd_basic::eprintln!(
                "Removing previous UKI '{}' that has not yet booted successfully.",
                image.display()
            );
        }
        remove_files([image])?;
    }
    Ok(dir.join(concat(&[name, "+".as_ref(), tries, ".efi".as_ref()])))
}

/// What the image is, and in which directories the addons for it are
fn find_image(kernel: Option<&OsString>) -> Result<Option<(PathBuf, Vec<PathBuf>)>> {
    let staging = PathBuf::from(variable("KERNEL_INSTALL_STAGING_AREA").unwrap_or_default());
    let staged = staging.join("uki.efi");
    let staged_extra = staging.join("uki.efi.extra.d");
    if staged.is_file() {
        return Ok(Some((staged, vec![staged_extra])));
    }
    let Some(kernel) = kernel.filter(|k| !k.is_empty()).map(PathBuf::from) else {
        return Ok(None);
    };
    if !kernel.is_file() {
        return Err(format!("Error: UKI '{}' not a file.", kernel.display()));
    }
    if !basename(&kernel).to_string_lossy().ends_with(".efi") {
        return Err(format!(
            "Error: {} is missing .efi suffix.",
            kernel.display()
        ));
    }
    let extra = with_suffix(&kernel, ".extra.d");
    Ok(Some((kernel, vec![extra, staged_extra])))
}

fn run(args: &[OsString]) -> Result {
    let command = argument(args, 1)?;
    let version = argument(args, 2)?;
    let token = variable("KERNEL_INSTALL_ENTRY_TOKEN").unwrap_or_default();
    let name = entry_name(&token, version);
    let root = variable("KERNEL_INSTALL_BOOT_ROOT").unwrap_or_default();
    let dir = PathBuf::from(concat(&[root.as_os_str(), "/EFI/Linux".as_ref()]));

    if command == "remove" {
        return remove(&dir, &name);
    }
    if command != "add" || variable("KERNEL_INSTALL_LAYOUT").is_none_or(|l| l != "uki") {
        return Ok(());
    }
    if !dir.is_dir() {
        verbose!("creating {}", dir.display());
        make_directory(&dir)?;
    }
    let image = match tries()? {
        Some(tries) => count_tries(&dir, &name, &tries)?,
        None => dir.join(concat(&[&name, OsStr::new(".efi")])),
    };
    let Some((source, extras)) = find_image(args.get(4))? else {
        verbose!("No UKI available. Nothing to do.");
        return Ok(());
    };
    verbose!("Installing {} as {}", source.display(), image.display());
    install_file(&source, &image)?;

    let extra_dir = dir.join(concat(&[&name, OsStr::new(".efi.extra.d")]));
    for file in extras.iter().flat_map(|e| find(e, "".as_ref(), "")) {
        if !file.is_file() {
            continue;
        }
        let to = extra_dir.join(basename(&file));
        verbose!("Installing {} as {}", file.display(), to.display());
        make_directory(&extra_dir)?;
        install_file(&file, &to)?;
    }
    chown_root(&image);
    Ok(())
}

fn main() -> ExitCode {
    kernel_install_plugin::main(run)
}
