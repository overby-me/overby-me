//! `--generate-fstab=` and `--generate-crypttab=`

use super::types::*;
use crate::arguments::arg;
use nix::fcntl::OFlag;
use sd_basic::fileio::read_full_file_string;
use sd_basic::fs_util::fchmod_umask;
use sd_basic::gpt::PartitionDesignator;
use sd_basic::io_util::loop_write;
use sd_basic::path_util::path_join;
use sd_basic::string_util::{find_line, find_line_after};
use sd_basic::tmpfile_util::{LinkTmpfileFlags, link_tmpfile, open_tmpfile_linkable};
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_info, log_notice};
use sd_dissect::dissect_image::partition_pick_mount_options_as_string;
use std::fmt::Write as _;
use std::os::fd::AsFd;

fn need_fstab_one(p: &Partition) -> bool {
    !p.dropped && p.format.is_some() && !p.mountpoints.is_empty()
}

fn need_crypttab_one(p: &Partition) -> bool {
    !p.dropped && p.encrypt != EncryptMode::Off && p.encrypted_volume.is_some()
}

/// Of VFAT the UUID has the first 32 bits only.
fn what(p: &Partition) -> String {
    if p.format.as_deref() == Some("vfat") {
        let b = p.fs_uuid.bytes;
        format!("UUID={:02X}{:02X}-{:02X}{:02X}", b[0], b[1], b[2], b[3])
    } else {
        format!("UUID={}", p.fs_uuid.to_uuid_string())
    }
}

/// Written to a file that gets its name at the end. `mode` is applied with the umask.
fn write_file(path: &str, text: &str, replace: bool, mode: Option<libc::mode_t>) -> Result {
    let flags = OFlag::O_WRONLY | OFlag::O_CLOEXEC;
    let (fd, t) = open_tmpfile_linkable(path, flags)
        .map_err(|e| log_error_errno!(e, "Failed to open temporary file for {path}"))?;
    let mut cleanup =
        sd_basic::tmpfile_util::TmpfileCleanup::new(sd_basic::fd_util::AT_FDCWD, t.clone());
    let link = |e| log_error_errno!(e, "Failed to link temporary file to {path}");
    loop_write(fd.as_fd(), text).map_err(link)?;
    if let Some(mode) = mode {
        fchmod_umask(fd.as_fd(), mode).map_err(|e| {
            log_error_errno!(e, "Failed to adjust access mode of generated fstab file")
        })?;
    }
    let flags = if replace {
        LinkTmpfileFlags::REPLACE
    } else {
        LinkTmpfileFlags::empty()
    };
    link_tmpfile(fd.as_fd(), t.as_deref(), path, flags).map_err(link)?;
    cleanup.disarm();
    log_info!("{path} written.");
    Ok(())
}

impl Context {
    pub fn context_fstab(&self) -> Result {
        let Some(generate_fstab) = &arg().generate_fstab else {
            return Ok(());
        };
        if !self.iter().any(need_fstab_one) {
            log_notice!(
                "MountPoint= is not specified for any eligible partitions, not generating {generate_fstab}"
            );
            return Ok(());
        }
        if arg().dry_run {
            log_notice!("Running in dry run mode, not generating {generate_fstab}");
            return Ok(());
        }

        let mut text = format!("{AUTOMATIC_FSTAB_HEADER_START}\n");
        for p in self.iter().filter(|p| need_fstab_one(p)) {
            let esp = matches!(
                p.type_.designator,
                Some(PartitionDesignator::Esp | PartitionDesignator::Xbootldr)
            );
            let root = p.type_.designator == Some(PartitionDesignator::Root);
            for m in &p.mountpoints {
                // Only the ESP, XBOOTLDR and /tmp/ are special, so any other type will do for unknown ones.
                let picked = partition_pick_mount_options_as_string(
                    p.type_.designator.unwrap_or(PartitionDesignator::Root),
                    p.format.as_deref(),
                    true,
                    !esp,
                );
                let options: Vec<&str> = [Some(picked.as_str()), m.options.as_deref()]
                    .into_iter()
                    .flatten()
                    .filter(|o| !o.is_empty())
                    .collect();
                let _ = writeln!(
                    text,
                    "{} {} {} {} 0 {}",
                    what(p),
                    m.where_,
                    p.format(),
                    options.join(","),
                    if root { 1 } else { 2 }
                );
            }
        }
        let _ = writeln!(text, "{AUTOMATIC_FSTAB_HEADER_END}");

        let path = path_join(&[
            arg().copy_source.as_deref().unwrap_or_default(),
            generate_fstab,
        ]);
        if arg().append_fstab == AppendMode::Auto {
            match read_full_file_string(&path) {
                Err(Errno::ENOENT) => log_debug!("File fstab not found in {path}"),
                Err(e) => return Err(log_error_errno!(e, "Failed to open {path}")),
                // Our section gets replaced, the rest stays.
                Ok(c) => match find_line(&c, AUTOMATIC_FSTAB_HEADER_START) {
                    Some(acs) => {
                        text += &c[..c.len() - acs.len()];
                        text +=
                            find_line_after(acs, AUTOMATIC_FSTAB_HEADER_END).unwrap_or_default();
                    }
                    None => text += &c,
                },
            }
        }
        write_file(
            &path,
            &text,
            arg().append_fstab != AppendMode::No,
            Some(0o666),
        )
    }

    /// `late` is the second call, for options that are known only once the volumes exist.
    pub fn context_crypttab(&self, late: bool) -> Result {
        let Some(generate_crypttab) = &arg().generate_crypttab else {
            return Ok(());
        };
        if !self.iter().any(need_crypttab_one) {
            log_notice!(
                "EncryptedVolume= is not specified for any eligible partitions, not generating {generate_crypttab}"
            );
            return Ok(());
        }
        if arg().dry_run {
            log_notice!("Running in dry run mode, not generating {generate_crypttab}");
            return Ok(());
        }

        let mut text = String::from("# Automatically generated by systemd-repart\n\n");
        for p in self.iter().filter(|p| need_crypttab_one(p)) {
            let Some(v) = &p.encrypted_volume else {
                continue;
            };
            let uuid = p.luks_uuid.to_uuid_string();
            let name = v.name.clone().unwrap_or_else(|| format!("luks-{uuid}"));
            let _ = writeln!(
                text,
                "{name} UUID={uuid} {} {}",
                v.keyfile
                    .as_deref()
                    .filter(|k| !k.is_empty())
                    .unwrap_or("-"),
                v.options.as_deref().unwrap_or_default()
            );
        }
        let path = path_join(&[
            arg().copy_source.as_deref().unwrap_or_default(),
            generate_crypttab,
        ]);
        write_file(&path, &text, late, None)
    }
}
