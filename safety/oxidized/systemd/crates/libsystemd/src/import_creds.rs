//! Early-boot import of system credentials, after upstream's
//! `src/core/import-creds.c`.
//!
//! Credentials handed over by the VMM (SMBIOS OEM strings, qemu's fw_cfg), the
//! kernel command line, the boot loader and the initrd end up in
//! `/run/credentials/@system`. The untrusted ones from the boot loader go to
//! `/run/credentials/@encrypted` instead, and still have to be authenticated.

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use log::{debug, info, warn};
use nix::mount::{MsFlags, mount};

pub const SYSTEM_DIRECTORY: &str = "/run/credentials/@system";
pub const ENCRYPTED_DIRECTORY: &str = "/run/credentials/@encrypted";
const INITRD_DIRECTORY: &str = "/run/credentials/@initrd";
const FW_CFG_DIRECTORY: &str = "/sys/firmware/qemu_fw_cfg/by_name/opt/io.systemd.credentials";

/// Bounds a single credential as well as all of them together.
const SIZE_MAX: usize = 1024 * 1024;

/// `credential_name_valid()`: a file name that is also a valid fd name.
#[must_use]
pub fn credential_name_valid(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name != "."
        && name != ".."
        && !name.contains(['/', ':'])
        && name.chars().all(|c| (' '..='\u{7e}').contains(&c))
}

/// The credentials found so far, before anything is written.
#[derive(Default)]
struct Collected {
    credentials: Vec<(String, Vec<u8>)>,
    size: usize,
}

impl Collected {
    /// The first assignment of a name wins, as it does upstream.
    fn add(&mut self, name: &str, value: Vec<u8>) {
        if !credential_name_valid(name) {
            warn!("Credential name '{name}' is invalid, ignoring.");
        } else if self.credentials.iter().any(|(n, _)| n == name) {
            debug!("Credential '{name}' set twice, ignoring.");
        } else if value.len() > SIZE_MAX - self.size {
            warn!("Credential '{name}' exceeds the size limit, skipping.");
        } else {
            self.size += value.len();
            self.credentials.push((name.to_owned(), value));
        }
    }

    /// Unpack a series of NUL-terminated SMBIOS OEM strings.
    fn add_smbios_strings(&mut self, data: &[u8]) {
        for string in data.split(|b| *b == 0) {
            let (assignment, encoded) =
                if let Some(s) = string.strip_prefix(b"io.systemd.credential:") {
                    (s, false)
                } else if let Some(s) = string.strip_prefix(b"io.systemd.credential.binary:") {
                    (s, true)
                } else {
                    continue;
                };
            let Some(eq) = assignment.iter().position(|b| *b == b'=') else {
                warn!("SMBIOS OEM string lacks '=' character, ignoring.");
                continue;
            };
            let name = String::from_utf8_lossy(&assignment[..eq]).into_owned();
            self.add_encoded(&name, &assignment[eq + 1..], encoded);
        }
    }

    /// Pick `systemd.set_credential=` and its binary variant off the kernel
    /// command line.
    fn add_cmdline(&mut self, cmdline: &str) {
        for (key, value) in kernel_words(cmdline) {
            let encoded = match key.as_str() {
                "systemd.set_credential" => false,
                "systemd.set_credential_binary" => true,
                _ => continue,
            };
            match value.as_deref().unwrap_or_default().split_once(':') {
                Some((name, value)) => self.add_encoded(name, value.as_bytes(), encoded),
                None => warn!("Credential assignment on the kernel command line lacks ':'."),
            }
        }
    }

    fn add_encoded(&mut self, name: &str, value: &[u8], encoded: bool) {
        if !encoded {
            self.add(name, value.to_vec());
        } else if let Some(value) = unbase64(value) {
            self.add(name, value);
        } else {
            warn!("Failed to decode binary credential '{name}', ignoring.");
        }
    }

    /// Read every file of a directory, or only those carrying `suffix`, which
    /// is then dropped from the name.
    fn add_directory(&mut self, dir: &str, suffix: &str) {
        for path in sorted_entries(dir) {
            let name = file_name(&path);
            if let Some(name) = name.strip_suffix(suffix)
                && path.symlink_metadata().is_ok_and(|m| m.is_file())
            {
                match std::fs::read(&path) {
                    Ok(value) => self.add(name, value),
                    Err(e) => warn!("Failed to read {}, ignoring: {e}", path.display()),
                }
            }
        }
    }
}

fn sorted_entries(dir: &str) -> Vec<PathBuf> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|d| d.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    entries.sort();
    entries
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Split a kernel command line into keys and values. Double quotes protect
/// white space and are dropped.
#[must_use]
pub fn kernel_words(cmdline: &str) -> Vec<(String, Option<String>)> {
    let mut words = vec![String::new()];
    let mut quoted = false;
    for c in cmdline.chars() {
        match c {
            '"' => quoted = !quoted,
            c if c.is_ascii_whitespace() && !quoted => words.push(String::new()),
            c => words.last_mut().unwrap().push(c),
        }
    }
    words
        .into_iter()
        .filter(|w| !w.is_empty())
        .map(|w| match w.split_once('=') {
            Some((key, value)) => (key.to_owned(), Some(value.to_owned())),
            None => (w, None),
        })
        .collect()
}

fn unbase64(input: &[u8]) -> Option<Vec<u8>> {
    use base64::Engine;
    let dense: Vec<u8> = input
        .iter()
        .copied()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    base64::engine::general_purpose::STANDARD.decode(dense).ok()
}
/// The OEM strings of every SMBIOS type 11 table.
fn read_smbios11() -> Vec<Vec<u8>> {
    (0..)
        .map_while(|i| std::fs::read(format!("/sys/firmware/dmi/entries/11-{i}/raw")).ok())
        .filter_map(|table| {
            // Four bytes of header, whose second one is the size of the
            // formatted part, then the number of strings.
            let formatted = usize::from(*table.get(1)?);
            (formatted >= 5).then(|| table.get(formatted..).map(<[u8]>::to_vec))?
        })
        .collect()
}

fn mount_flags(read_only: bool) -> MsFlags {
    let flags = MsFlags::MS_NODEV
        | MsFlags::MS_NOEXEC
        | MsFlags::MS_NOSUID
        | MsFlags::from_bits_retain(libc::MS_NOSYMFOLLOW);
    if read_only {
        flags | MsFlags::MS_RDONLY
    } else {
        flags
    }
}

const NONE: Option<&str> = None;

/// Write credentials to `dir`, on a file system that is never swapped out if
/// `protect` is set, and make the directory read-only.
fn store(dir: &str, collected: &Collected, protect: bool, variable: &str) -> std::io::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create("/run/credentials")?;
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }

    // Fails unless a previous stage has mounted something here already.
    let remounted = mount(
        NONE,
        dir,
        NONE,
        MsFlags::MS_BIND | MsFlags::MS_REMOUNT | mount_flags(false),
        NONE,
    );
    if remounted.is_err() {
        let options = format!("mode=0700,nr_inodes=1024,size={SIZE_MAX},noswap");
        let mounted = protect
            && (mount(
                Some("tmpfs"),
                dir,
                Some("tmpfs"),
                mount_flags(false),
                Some(options.as_str()),
            )
            .is_ok()
                || mount(
                    Some("ramfs"),
                    dir,
                    Some("ramfs"),
                    mount_flags(false),
                    Some("mode=0700"),
                )
                .is_ok());
        if !mounted {
            let _ = mount(Some(dir), dir, NONE, MsFlags::MS_BIND, NONE);
        }
    }

    for (name, value) in &collected.credentials {
        let written = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o400)
            .open(Path::new(dir).join(name))
            .and_then(|mut f| f.write_all(value));
        match written {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
                warn!("Failed to write credential '{name}': {e}");
            }
            _ => {}
        }
    }

    let _ = mount(
        NONE,
        dir,
        NONE,
        MsFlags::MS_BIND | MsFlags::MS_REMOUNT | mount_flags(true),
        NONE,
    );
    // SAFETY: only called while PID 1 is still single-threaded.
    unsafe { std::env::set_var(variable, dir) };
    Ok(())
}

/// `systemd.import_credentials=`, with or without `rd.` in the initrd.
fn import_enabled(cmdline: &str, in_initrd: bool) -> bool {
    kernel_words(cmdline)
        .into_iter()
        .rfind(|(key, _)| {
            key == "systemd.import_credentials"
                || (in_initrd && key == "rd.systemd.import_credentials")
        })
        .and_then(|(_, value)| value)
        .is_none_or(|v| !matches!(v.as_str(), "0" | "no" | "n" | "false" | "f" | "off"))
}

/// Import all credentials the system was started with. Must run before any
/// thread is started, since it exports the directories to the environment.
pub fn import() {
    let in_initrd = crate::config::in_initrd();
    let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
    let mut system = Collected::default();

    let received = std::env::var("CREDENTIALS_DIRECTORY").ok();
    if received.is_some() || std::env::var_os("ENCRYPTED_CREDENTIALS_DIRECTORY").is_some() {
        // An earlier stage has imported them. Only the initrd may add more.
        match received.as_deref() {
            Some(SYSTEM_DIRECTORY) => {}
            Some(dir) => {
                let _ = std::fs::create_dir_all("/run/credentials");
                let _ = std::os::unix::fs::symlink(dir, SYSTEM_DIRECTORY);
                return report();
            }
            None => return report(),
        }
    } else if !import_enabled(&cmdline, in_initrd) {
        info!("systemd.import_credentials=no is set, skipping importing of credentials.");
        return;
    } else {
        if in_initrd {
            let mut untrusted = Collected::default();
            untrusted.add_directory("/.extra/credentials", ".cred");
            untrusted.add_directory("/.extra/global_credentials", ".cred");
            if !untrusted.credentials.is_empty()
                && let Err(e) = store(
                    ENCRYPTED_DIRECTORY,
                    &untrusted,
                    false,
                    "ENCRYPTED_CREDENTIALS_DIRECTORY",
                )
            {
                warn!("Failed to import credentials from the boot loader: {e}");
            }
            system.add_directory("/.extra/system_credentials", ".cred");
        }
        if std::env::var_os("container").is_none() {
            for entry in sorted_entries(FW_CFG_DIRECTORY) {
                if let Ok(value) = std::fs::read(entry.join("raw")) {
                    system.add(&file_name(&entry), value);
                }
            }
            for strings in read_smbios11() {
                system.add_smbios_strings(&strings);
            }
        }
        system.add_cmdline(&cmdline);
    }

    if !in_initrd {
        system.add_directory(INITRD_DIRECTORY, "");
        let _ = std::fs::remove_dir_all(INITRD_DIRECTORY);
    }

    if !system.credentials.is_empty()
        && let Err(e) = store(SYSTEM_DIRECTORY, &system, true, "CREDENTIALS_DIRECTORY")
    {
        warn!("Failed to import credentials: {e}");
    }
    report();
}

fn report() {
    if let Some(address) = read_system_credential("vmm.notify_socket")
        && !address.is_empty()
    {
        // SAFETY: only called while PID 1 is still single-threaded.
        unsafe { std::env::set_var("NOTIFY_SOCKET", address) };
    }
    let names = |variable: &str| {
        std::env::var(variable)
            .map(|dir| sorted_entries(&dir).iter().map(|p| file_name(p)).collect())
            .unwrap_or_else(|_| Vec::new())
    };
    let (regular, untrusted) = (
        names("CREDENTIALS_DIRECTORY"),
        names("ENCRYPTED_CREDENTIALS_DIRECTORY"),
    );
    if !regular.is_empty() {
        info!("Received regular credentials: {}", regular.join(", "));
    }
    if !untrusted.is_empty() {
        info!("Received untrusted credentials: {}", untrusted.join(", "));
    }
    info!(
        "Acquired {} regular credentials, {} untrusted credentials.",
        regular.len(),
        untrusted.len()
    );
}

/// Read a credential passed to the system as a whole.
#[must_use]
pub fn read_system_credential(name: &str) -> Option<String> {
    let dir = std::env::var_os("CREDENTIALS_DIRECTORY")?;
    std::fs::read_to_string(Path::new(&dir).join(name)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(c: &Collected) -> Vec<(&str, &[u8])> {
        c.credentials
            .iter()
            .map(|(n, v)| (n.as_str(), v.as_slice()))
            .collect()
    }

    #[test]
    fn smbios_strings_carry_plain_and_encoded_values() {
        let mut c = Collected::default();
        c.add_smbios_strings(
            b"unrelated\0io.systemd.credential:a=b=c\0\
              io.systemd.credential.binary:d=AAEC\0\
              io.systemd.credential:a=again\0io.systemd.credential:x/y=z\0\0",
        );
        assert_eq!(names(&c), [("a", &b"b=c"[..]), ("d", &[0, 1, 2])]);
    }

    #[test]
    fn cmdline_credentials_respect_quotes() {
        let mut c = Collected::default();
        c.add_cmdline(
            "quiet \"systemd.set_credential=motd:hello world\" \
             systemd.set_credential_binary=waldi:d29vb29mZmZ3dWZmZnd1ZmYK systemd.set_credential=x",
        );
        assert_eq!(
            names(&c),
            [
                ("motd", &b"hello world"[..]),
                ("waldi", b"woooofffwufffwuff\n")
            ]
        );
    }

    #[test]
    fn the_total_size_is_bounded() {
        let mut c = Collected::default();
        c.add("big", vec![0; SIZE_MAX - 1]);
        c.add("two", vec![0; 2]);
        c.add("one", vec![0; 1]);
        assert_eq!(c.credentials.len(), 2);
    }

    #[test]
    fn import_can_be_disabled_per_stage() {
        assert!(import_enabled("quiet", false));
        assert!(!import_enabled("systemd.import_credentials=no", false));
        assert!(import_enabled("rd.systemd.import_credentials=no", false));
        assert!(!import_enabled("rd.systemd.import_credentials=no", true));
    }
}
