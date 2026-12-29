//! systemd-pstore: `src/pstore/pstore.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libselinux.so.1";
}

use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::process::ExitCode;

use nix::dir::Dir;
use nix::fcntl::OFlag;
use nix::sys::stat::Mode;
use sd_basic::conf_parser::{
    ConfigParseFlags, config_item_perf_lookup, config_parse_bool, config_parse_enum,
    config_parse_standard_file_with_dropins,
};
use sd_basic::copy::{CopyFlags, copy_file_atomic};
use sd_basic::dirent_util::read_entries;
use sd_basic::errno::errno_of;
use sd_basic::fileio::read_full_virtual_file;
use sd_basic::log::LOG_ERR;
use sd_basic::mkdir::mkdir_parents;
use sd_basic::parse_util::safe_atou64_full;
use sd_basic::path_util::path_join;
use sd_basic::{
    Errno, Result, config_items, log_debug, log_error_errno, log_full_errno_field,
    log_warning_errno, string_table,
};
use sd_journal::journal_send::sd_journal_sendv;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};

string_table! {
    enum PStoreStorage {
        None = "none",
        External = "external",
        Journal = "journal",
    }
}

struct Args {
    storage: PStoreStorage,
    unlink: bool,
    sourcedir: String,
    archivedir: String,
}

config_items! {
    fn pstore_lookup(args: &mut Args) {
        "PStore.Unlink": config_parse_bool => args.unlink;
        "PStore.Storage": |c, args| {
            config_parse_enum(c, &mut args.storage, PStoreStorage::from_string)
        };
    }
}

struct PStoreEntry {
    name: String,
    handled: bool,
    content: Vec<u8>,
}

impl Args {
    fn archive_path(&self, subdirs: &[&str], name: &str) -> String {
        let mut parts = vec![self.archivedir.as_str()];
        parts.extend_from_slice(subdirs);
        parts.push(name);
        path_join(&parts)
    }

    fn move_file(&self, pe: &mut PStoreEntry, subdirs: &[&str]) -> Result {
        if pe.handled {
            return Ok(());
        }
        let ifd_path = path_join(&[&self.sourcedir, &pe.name]);
        let ofd_path = self.archive_path(subdirs, &pe.name);
        let external = self.storage == PStoreStorage::External;

        // The journal always gets it, whatever the storage is.
        let message = if external {
            format!("MESSAGE=PStore {} moved to {ofd_path}", pe.name)
        } else {
            format!("MESSAGE=PStore {}.", pe.name)
        };
        let file = [b"FILE=".as_slice(), &pe.content].concat();
        let mut iovec = vec![message.as_bytes()];
        if !pe.content.is_empty() {
            iovec.push(&file);
        }
        sd_journal_sendv(&iovec).map_err(|e| log_error_errno!(e, "Failed to log pstore entry"))?;

        if external {
            mkdir_parents(&ofd_path, 0o755)
                .map_err(|e| log_error_errno!(e, "Failed to create directory {ofd_path}"))?;
            copy_file_atomic(&ifd_path, &ofd_path, 0o600, CopyFlags::REPLACE).map_err(|e| {
                log_full_errno_field!(
                    LOG_ERR,
                    e,
                    "Failed to copy_file_atomic: {ifd_path} to {ofd_path}"
                )
            })?;
        }

        // What did not get that far stays in pstore.
        if self.unlink {
            let _ = nix::unistd::unlink(ifd_path.as_str());
        }
        pe.handled = true;
        Ok(())
    }

    /// Puts the parts together that a dump was cut into to fit into the storage of the firmware.
    fn append_dmesg(&self, pe: &PStoreEntry, subdirs: &[&str]) -> Result {
        if self.storage != PStoreStorage::External || pe.content.is_empty() {
            return Ok(());
        }
        let ofd_path = self.archive_path(subdirs, "dmesg.txt");
        let mut f = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o640)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NOCTTY)
            .open(&ofd_path)
            .map_err(|e| log_error_errno!(errno_of(&e), "Failed to open file {ofd_path}"))?;
        let n = f
            .write(&pe.content)
            .map_err(|e| log_error_errno!(errno_of(&e), "Failed to store dmesg to {ofd_path}"))?;
        if n != pe.content.len() {
            return Err(log_error_synthetic!(
                Errno::EIO,
                "Failed to store dmesg to {ofd_path}. {} bytes are lost.",
                pe.content.len() - n
            ));
        }
        Ok(())
    }

    /// Dumps of the kernel come in parts, whose names tell which belong together. The last one has the
    /// beginning of the text.
    fn process_dmesg_files(&self, list: &mut [PStoreEntry]) {
        let mut erst_subdir = String::new();
        let mut last_record_id = 0u64;

        for pe in list.iter_mut().rev() {
            // The kernel could not decompress these.
            if pe.handled || pe.name.ends_with(".enc.z") || !pe.name.starts_with("dmesg-") {
                continue;
            }
            let name = pe.name.clone();
            // The prefix depends on the version of the kernel.
            let efi = name
                .strip_prefix("dmesg-efi-")
                .or_else(|| name.strip_prefix("dmesg-efi_pstore-"));

            if let Some(p) = efi {
                // <time><2 digits for the part><3 digits for the count>, see efi_pstore_write() in the kernel.
                let (Some(base), Some(count)) = (
                    p.len().checked_sub(5).and_then(|n| p.get(..n)),
                    p.get(p.len().saturating_sub(3)..),
                ) else {
                    continue;
                };
                if base.is_empty() {
                    continue;
                }
                let _ = self.move_file(pe, &[base, count]);
                let _ = self.append_dmesg(pe, &[base, count]);
            } else if let Some(p) = name.strip_prefix("dmesg-erst-") {
                // The numbers only go up, see erst_writer() in the kernel. A gap begins another dump.
                let Ok(record_id) = safe_atou64_full(p, 10) else {
                    continue;
                };
                if last_record_id.wrapping_sub(1) != record_id {
                    p.clone_into(&mut erst_subdir);
                }
                let _ = self.move_file(pe, &[&erst_subdir]);
                let _ = self.append_dmesg(pe, &[&erst_subdir]);
                last_record_id = record_id;
            } else {
                log_debug!("Unknown backend, ignoring \"{name}\".");
            }
        }
    }
}

fn list_files(sourcepath: &str) -> Result<Vec<PStoreEntry>> {
    let flags = OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    let mut d = Dir::open(sourcepath, flags, Mode::empty())
        .map_err(|e| log_error_errno!(e, "Failed to opendir {sourcepath}"))?;
    let entries = read_entries(&mut d)
        .map_err(|e| log_error_errno!(e, "Failed to iterate through {sourcepath}"))?;

    let mut list = Vec::new();
    for de in entries {
        let Some(name) = de.name() else { continue };
        let ifd_path = path_join(&[sourcepath, name]);
        match read_full_virtual_file(&ifd_path) {
            Ok(content) => list.push(PStoreEntry {
                name: name.to_owned(),
                handled: false,
                content,
            }),
            Err(e) => {
                log_warning_errno!(e, "Failed to read file {ifd_path}, skipping");
            }
        }
    }
    Ok(list)
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "main_function() hands over the arguments"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    let mut args = Args {
        storage: PStoreStorage::External,
        unlink: true,
        sourcedir: "/sys/fs/pstore".into(),
        archivedir: "/var/lib/systemd/pstore".into(),
    };
    match &argv[..] {
        [] | [_] => {}
        [_, source, archive] => {
            args.sourcedir = source.to_string_lossy().into_owned();
            args.archivedir = archive.to_string_lossy().into_owned();
        }
        _ => {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "This program takes zero or two arguments."
            ));
        }
    }

    // Whatever is wrong with it has been logged, and is no reason to lose a dump.
    let _ = config_parse_standard_file_with_dropins(
        "systemd/pstore.conf",
        Some(&["PStore"]),
        &config_item_perf_lookup(pstore_lookup),
        ConfigParseFlags::WARN,
        &mut args,
    );
    log_debug!("Selected storage: {}.", args.storage);
    log_debug!(
        "Selected unlink: {}.",
        if args.unlink { "yes" } else { "no" }
    );
    if args.storage == PStoreStorage::None {
        return Ok(0);
    }

    let mut list = list_files(&args.sourcedir)?;
    list.sort_by(|a, b| a.name.cmp(&b.name));

    args.process_dmesg_files(&mut list);
    for pe in &mut list {
        let _ = args.move_file(pe, &[]);
    }
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
