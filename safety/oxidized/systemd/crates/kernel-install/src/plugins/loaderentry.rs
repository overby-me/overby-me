//! `src/kernel-install/90-loaderentry.install.in`: puts the kernel, its initrds and its devicetree into the boot partition, and writes an entry
//! of type #1 for them, <https://uapi-group.org/specifications/specs/boot_loader_specification/>.

sd_basic::link_shared_library!();

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use kernel_install_plugin::{
    Result, argument, basename, chown_root, concat, conf_root, config_file, entry_name, find,
    first_line, install_file, is_verbose, mount_point, remove_files, required_variable, tries,
    variable, verbose, with_suffix,
};
use sd_basic::build::GIT_VERSION;
use sd_basic::env_file::load_env_file_pairs;
use sd_basic::errno::{errno_of, strerror};
use sd_basic::virt::in_container;

struct Entry<'a> {
    version: &'a OsStr,
    machine_id: OsString,
    token: OsString,
    boot_root: PathBuf,
    /// Where the kernel goes
    directory: PathBuf,
    /// The same as the boot loader sees it, whose root is that of the partition
    directory_shown: OsString,
    /// The entry, without `.conf` at its end
    path: PathBuf,
    /// `$PRETTY_NAME`, and what the menu is sorted by
    title: OsString,
    sort_key: OsString,
    options: Vec<u8>,
}

/// Whatever is whitespace becomes one space.
fn squeeze(text: &[u8]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    for b in text {
        if !matches!(b, b' ' | b'\t' | b'\n') {
            out.push(*b);
        } else if out.last() != Some(&b' ') {
            out.push(b' ');
        }
    }
    if out.last() == Some(&b' ') {
        out.pop();
    }
    out
}

/// The lines of /etc/kernel/cmdline that are no comments
fn options_from_file(text: &[u8]) -> Vec<u8> {
    let is_comment = |line: &[u8]| line.trim_ascii_start().starts_with(b"#");
    let mut kept = Vec::new();
    for line in text.split_inclusive(|b| *b == b'\n') {
        if !is_comment(line) {
            kept.extend_from_slice(line);
        }
    }
    squeeze(&kept)
}

/// Those of the running kernel, without what its boot loader has added
fn options_from_proc(text: &[u8]) -> Vec<u8> {
    let is_ours =
        |o: &&[u8]| !o.is_empty() && !o.starts_with(b"BOOT_IMAGE=") && !o.starts_with(b"initrd=");
    let options: Vec<&[u8]> = text
        .split(|b| matches!(b, b' ' | b'\t' | b'\n'))
        .filter(is_ours)
        .collect();
    options.join(&b' ')
}

fn boot_options(machine_id: &OsStr, token: &OsStr) -> Vec<u8> {
    let read = |path: &Path| fs::read(path).unwrap_or_default();
    let mut options = if let Some(path) = config_file("cmdline") {
        options_from_file(&read(&path))
    } else if conf_root().is_some() || in_container() {
        // A container sees the command line of its host.
        Vec::new()
    } else {
        options_from_proc(&read(Path::new("/proc/cmdline")))
    };
    // If the entries are named after the machine ID, the system keeps it in the initrd and after a factory reset.
    const OPTION: &[u8] = b"systemd.machine_id=";
    if machine_id == token && !options.windows(OPTION.len()).any(|w| w == OPTION) {
        options.push(b' ');
        options.extend_from_slice(OPTION);
        options.extend_from_slice(machine_id.as_bytes());
    }
    options
}

/// The title and the sort key
fn names(version: &OsStr) -> (OsString, OsString) {
    let file = ["/etc/os-release", "/usr/lib/os-release"]
        .into_iter()
        .find(|f| Path::new(f).is_file());
    let pairs = file
        .and_then(|f| load_env_file_pairs(f).ok())
        .unwrap_or_default();
    let get = |name: &str| {
        let pairs = pairs.as_chunks().0.iter();
        pairs
            .rev()
            .find(|[key, value]| key == name && !value.is_empty())
            .map(|[_, value]| OsString::from(value))
    };
    (
        get("PRETTY_NAME").unwrap_or_else(|| concat(&[OsStr::new("Linux "), version])),
        get("IMAGE_ID").or_else(|| get("ID")).unwrap_or_default(),
    )
}

/// The file that `/etc/kernel/devicetree` names. Fails before anything has changed if that is empty.
fn devicetree() -> Result<Option<OsString>> {
    let Some(file) = config_file("devicetree") else {
        return Ok(None);
    };
    let name = first_line(&file);
    if name.is_empty() {
        return Err(format!(
            "Error: '{}' is empty or cannot be read.",
            file.display()
        ));
    }
    Ok(Some(name))
}

impl<'a> Entry<'a> {
    fn new(args: &'a [OsString]) -> Result<Self> {
        let version = argument(args, 2)?;
        let directory = argument(args, 3)?;
        let machine_id = required_variable(args, "KERNEL_INSTALL_MACHINE_ID")?;
        let token = required_variable(args, "KERNEL_INSTALL_ENTRY_TOKEN")?;
        let boot_root = PathBuf::from(required_variable(args, "KERNEL_INSTALL_BOOT_ROOT")?);
        let mounted = match variable("BOOT_MNT") {
            Some(mounted) => mounted,
            None => mount_point(&boot_root)?.into(),
        };
        let shown = if mounted == "/" {
            directory
        } else {
            let rest = directory.as_bytes().strip_prefix(mounted.as_bytes());
            rest.map_or(directory, OsStr::from_bytes)
        };
        let entries = concat(&[boot_root.as_os_str(), OsStr::new("/loader/entries/")]);
        Ok(Self {
            path: concat(&[&entries, &entry_name(&token, version)]).into(),
            version,
            machine_id,
            token,
            boot_root,
            directory: directory.into(),
            directory_shown: shown.into(),
            title: OsString::new(),
            sort_key: OsString::new(),
            options: Vec::new(),
        })
    }

    /// Those of the same entry with a counter of attempts to boot it
    fn counted(&self) -> Vec<PathBuf> {
        let dir = self.path.parent().unwrap_or(Path::new("/"));
        find(
            dir,
            &concat(&[basename(&self.path), OsStr::new("+")]),
            ".conf",
        )
    }

    fn remove(&self) -> Result {
        let modules = Path::new("/lib/modules").join(self.version);
        if modules.join("vmlinuz").is_file()
            && variable("KERNEL_INSTALL_BOOT_ENTRY_TYPE").is_some_and(|t| t == "type2")
        {
            verbose!("BOOT_ENTRY_TYPE=type2, not removing loader entries.");
            return Ok(());
        }
        verbose!("Removing {}*.conf", self.path.display());
        // Upstream takes everything that begins with this name: 6.1.10 goes together with 6.1.1.
        remove_files(
            [with_suffix(&self.path, ".conf")]
                .into_iter()
                .chain(self.counted()),
        )
    }

    /// Takes the place of entries for the same kernel, whether these had a counter or not.
    fn count_tries(&mut self, tries: &OsStr) -> Result {
        let old = with_suffix(&self.path, ".conf");
        if old.is_file() {
            if is_verbose() {
                sd_basic::eprintln!(
                    "Removing previous loader entry '{}' without boot counting.",
                    old.display()
                );
            }
            remove_files([old])?;
        }
        for entry in self.counted() {
            if is_verbose() {
                sd_basic::eprintln!(
                    "Removing previous loader entry '{}' that has not yet booted successfully.",
                    entry.display()
                );
            }
            remove_files([entry])?;
        }
        self.path = concat(&[self.path.as_os_str(), OsStr::new("+"), tries]).into();
        Ok(())
    }

    /// Returns how the boot loader finds it.
    fn install(&self, from: &Path, name: &OsStr) -> Result<OsString> {
        let to = concat(&[self.directory.as_os_str(), OsStr::new("/"), name]);
        install_file(from, Path::new(&to))?;
        chown_root(Path::new(&to));
        Ok(self.shown(name))
    }

    fn shown(&self, name: &OsStr) -> OsString {
        concat(&[&self.directory_shown, OsStr::new("/"), name])
    }

    fn install_devicetree(&self, name: &OsStr) -> Result<OsString> {
        let version = self.version;
        let dirs = [
            concat(&[
                "/usr/lib/firmware/".as_ref(),
                version,
                "/device-tree".as_ref(),
            ]),
            concat(&["/usr/lib/linux-image-".as_ref(), version]),
            concat(&["/usr/lib/modules/".as_ref(), version, "/dtb".as_ref()]),
        ];
        let file = conf_root()
            .into_iter()
            .chain(dirs.into_iter().map(PathBuf::from))
            .map(|d| PathBuf::from(concat(&[d.as_os_str(), OsStr::new("/"), name])))
            .find(|p| p.is_file())
            .ok_or_else(|| {
                format!(
                    "Error: could not find device tree blob '{}'.",
                    name.display()
                )
            })?;
        self.install(&file, basename(Path::new(name)))
    }

    /// First the microcode that others have made, then what was given, then the initrds that others have made.
    fn install_initrds(&self, given: &[OsString]) -> Result<Vec<OsString>> {
        let staging = PathBuf::from(variable("KERNEL_INSTALL_STAGING_AREA").unwrap_or_default());
        let all = find(&staging, "microcode".as_ref(), "")
            .into_iter()
            .chain(given.iter().map(PathBuf::from))
            .chain(find(&staging, "initrd".as_ref(), ""));
        let mut shown = Vec::new();
        for initrd in all {
            if !initrd.is_file() {
                return Err(format!("Error: '{}' is not a file.", initrd.display()));
            }
            let name = basename(&initrd);
            verbose!("Installing {}/{}", self.directory.display(), name.display());
            shown.push(self.install(&initrd, name)?);
        }
        Ok(shown)
    }

    fn write(
        &self,
        program: &OsStr,
        linux: &OsStr,
        devicetree: Option<&OsStr>,
        initrds: &[OsString],
    ) -> Result {
        let path = with_suffix(&self.path, ".conf");
        let dir = self.path.parent().unwrap_or(Path::new("/"));
        fs::create_dir_all(dir).map_err(|e| {
            format!(
                "mkdir: cannot create directory '{0}': {1}\nError: could not create loader entry directory '{0}'.",
                dir.display(),
                strerror(errno_of(&e))
            )
        })?;
        verbose!("Creating {}", path.display());

        let mut text = b"# Boot Loader Specification type#1 entry\n# File created by ".to_vec();
        text.extend_from_slice(program.as_bytes());
        text.extend_from_slice(format!(" (systemd {GIT_VERSION})\n").as_bytes());
        let mut line = |key: &str, value: &[u8]| {
            text.extend_from_slice(format!("{key:<10} ").as_bytes());
            text.extend_from_slice(value);
            text.push(b'\n');
        };
        line("title", self.title.as_bytes());
        line("version", self.version.as_bytes());
        if self.token == self.machine_id {
            line("machine-id", self.machine_id.as_bytes());
        }
        if !self.sort_key.is_empty() {
            line("sort-key", self.sort_key.as_bytes());
        }
        if !self.options.is_empty() {
            line("options", &self.options);
        }
        line("linux", linux.as_bytes());
        if let Some(devicetree) = devicetree {
            line("devicetree", devicetree.as_bytes());
        }
        for initrd in initrds {
            line("initrd", initrd.as_bytes());
        }
        if initrds.is_empty() {
            // Some plugins that make initrds put them where the entry would have them.
            let old = concat(&["initramfs-".as_ref(), self.version, ".img".as_ref()]);
            if self.directory.join("initrd").is_file() {
                line("initrd", self.shown("initrd".as_ref()).as_bytes());
            } else if self.boot_root.join(&old).is_file() {
                line(
                    "initrd",
                    concat(&["/".as_ref(), old.as_os_str()]).as_bytes(),
                );
            }
        }
        fs::File::create(&path)
            .and_then(|mut f| f.write_all(&text))
            .map_err(|e| {
                format!(
                    "{0}: {1}\nError: could not create loader entry '{0}'.",
                    path.display(),
                    strerror(errno_of(&e))
                )
            })
    }
}

fn run(args: &[OsString]) -> Result {
    let command = argument(args, 1)?;
    argument(args, 2)?;
    argument(args, 3)?;
    let layout = variable("KERNEL_INSTALL_LAYOUT").unwrap_or_default();
    if layout != "bls" {
        verbose!("KERNEL_INSTALL_LAYOUT={}, quitting.", layout.display());
        return Ok(());
    }
    let mut entry = Entry::new(args)?;
    if command == "remove" {
        return entry.remove();
    }
    if command != "add" {
        return Ok(());
    }

    (entry.title, entry.sort_key) = names(entry.version);
    entry.options = boot_options(&entry.machine_id, &entry.token);
    let devicetree = devicetree()?;
    if let Some(tries) = tries()? {
        entry.count_tries(&tries)?;
    }
    if !entry.directory.is_dir() {
        return Err(format!(
            "Error: entry directory '{}' does not exist",
            entry.directory.display()
        ));
    }
    let kernel = args.get(4).map(PathBuf::from).unwrap_or_default();
    let linux = entry.install(&kernel, "linux".as_ref())?;
    let devicetree = devicetree
        .map(|name| entry.install_devicetree(&name))
        .transpose()?;
    let initrds = entry.install_initrds(args.get(5..).unwrap_or_default())?;
    entry.write(&args[0], &linux, devicetree.as_deref(), &initrds)
}

fn main() -> ExitCode {
    kernel_install_plugin::main(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options() {
        let file = b"\nopt1  opt2\t\n  # comment\n#another\nopt3 # none\n";
        assert_eq!(options_from_file(file), b" opt1 opt2 opt3 # none");
        assert_eq!(options_from_file(b"# only a comment"), b"");
        assert_eq!(options_from_file(b""), b"");
        let proc = b"BOOT_IMAGE=/vmlinuz initrd=/initrd root=fake  quiet\n";
        assert_eq!(options_from_proc(proc), b"root=fake quiet");
    }
}
