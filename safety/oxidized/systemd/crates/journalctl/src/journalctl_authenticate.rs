//! `src/journal/journalctl-authenticate.c`: a new key pair for forward secure sealing.

use std::fmt::Write;
use std::os::fd::AsFd;

use nix::fcntl::OFlag;
use sd_basic::ansi_color::{ansi_highlight, ansi_highlight_red, ansi_normal, on_tty};
use sd_basic::chattr_util::{ChattrApplyFlags, chattr_secret};
use sd_basic::errno::errno_is_ioctl_not_supported;
use sd_basic::hostname_setup::gethostname_malloc;
use sd_basic::hostname_util::hostname_cleanup;
use sd_basic::id128::{sd_id128_get_boot, sd_id128_get_machine};
use sd_basic::io_util::loop_write;
use sd_basic::log::{LOG_DEBUG, LOG_WARNING};
use sd_basic::qrcode_util::print_qrcode;
use sd_basic::random_util::crypto_random_bytes;
use sd_basic::stat_util::is_dir;
use sd_basic::string_util::string_erase;
use sd_basic::time::{format_timespan, now};
use sd_basic::tmpfile_util::{LinkTmpfileFlags, link_tmpfile, open_tmpfile_linkable};
use sd_basic::{
    Errno, Result, log_debug, log_error, log_error_errno, log_error_errno_field, log_full_errno,
    log_info,
};
use sd_journal::fsprg::{
    FSPRG_RECOMMENDED_SECPAR, FSPRG_RECOMMENDED_SEEDLEN, fsprg_generate_state, fsprg_state_size,
};
use sd_journal::journal_authenticate::{FSS_HEADER_SIGNATURE, FSS_HEADER_SIZE, FssHeader};
use sd_varlink::json::{Builder, FormatFlags, dump_stdout};

use crate::journalctl::Args;

/// Wiped when it is no longer needed
struct Secret<T: AsMut<[u8]>>(T);

impl<T: AsMut<[u8]>> Drop for Secret<T> {
    fn drop(&mut self) {
        for b in self.0.as_mut() {
            // SAFETY: a valid reference. Volatile, so that it is not optimized away.
            unsafe { std::ptr::write_volatile(b, 0) };
        }
    }
}

fn format_key(seed: &[u8], start: u64, interval: u64) -> String {
    let mut key = String::new();
    for (i, b) in seed.iter().enumerate() {
        let separator = if i > 0 && i % 3 == 0 { "-" } else { "" };
        let _ = write!(key, "{separator}{b:02x}");
    }
    let _ = write!(key, "/{start:x}-{interval:x}");
    key
}

pub fn action_setup_keys(args: &Args) -> Result {
    match is_dir("/var/log/journal/", false) {
        Ok(true) => {}
        Ok(false) => {
            log_error!(
                "/var/log/journal is not a directory, must be using persistent logging for FSS."
            );
            return Err(Errno::ENOTDIR);
        }
        Err(Errno::ENOENT) => {
            log_error_errno_field!(
                Errno::ENOENT,
                "Directory /var/log/journal/ does not exist, must be using persistent logging for FSS."
            );
            return Err(Errno::ENOENT);
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to check if /var/log/journal/ is a directory"
            ));
        }
    }

    let machine =
        sd_id128_get_machine().map_err(|e| log_error_errno!(e, "Failed to get machine ID"))?;
    let boot = sd_id128_get_boot().map_err(|e| log_error_errno!(e, "Failed to get boot ID"))?;

    let path = format!("/var/log/journal/{machine}/fss");
    if args.force {
        match nix::unistd::unlink(path.as_str()) {
            Ok(()) | Err(Errno::ENOENT) => {}
            Err(e) => return Err(log_error_errno!(e, "Failed to remove \"{path}\"")),
        }
    } else if nix::unistd::access(path.as_str(), nix::unistd::AccessFlags::F_OK).is_ok() {
        log_error!("Sealing key file {path} exists already. Use --force to recreate.");
        return Err(Errno::EEXIST);
    }

    let mut seed = Secret([0; FSPRG_RECOMMENDED_SEEDLEN]);
    let mut state = Secret(vec![0; fsprg_state_size(FSPRG_RECOMMENDED_SECPAR)]);

    if !args.quiet {
        log_info!("Generating seed...");
    }
    crypto_random_bytes(&mut seed.0)
        .map_err(|e| log_error_errno!(e, "Failed to acquire random seed"))?;

    if !args.quiet {
        log_info!("Generating sealing key...");
    }
    fsprg_generate_state(FSPRG_RECOMMENDED_SECPAR, 0, &seed.0, &mut state.0)
        .map_err(|e| log_error_errno!(e, "Failed to generate sealing key"))?;

    let n = now(libc::CLOCK_REALTIME) / args.interval;

    let (fd, tmpfile) = open_tmpfile_linkable(&path, OFlag::O_WRONLY | OFlag::O_CLOEXEC)
        .map_err(|e| log_error_errno!(e, "Failed to open a temporary file for {path}"))?;

    if let Err(e) = chattr_secret(fd.as_fd(), ChattrApplyFlags::WARN_UNSUPPORTED_FLAGS) {
        let level = if errno_is_ioctl_not_supported(e) || args.quiet {
            LOG_DEBUG
        } else {
            LOG_WARNING
        };
        log_full_errno!(
            level,
            e,
            "Failed to set file attributes on a temporary file for '{path}', ignoring"
        );
    }

    let h = FssHeader {
        signature: FSS_HEADER_SIGNATURE,
        compatible_flags: 0,
        incompatible_flags: 0,
        machine_id: machine,
        boot_id: boot,
        header_size: FSS_HEADER_SIZE as u64,
        start_usec: n * args.interval,
        interval_usec: args.interval,
        fsprg_secpar: FSPRG_RECOMMENDED_SECPAR,
        fsprg_state_size: state.0.len() as u64,
    };
    let written = loop_write(fd.as_fd(), h.to_bytes())
        .map_err(|e| log_error_errno!(e, "Failed to write header"))
        .and_then(|()| {
            loop_write(fd.as_fd(), &state.0)
                .map_err(|e| log_error_errno!(e, "Failed to write state"))
        })
        .and_then(|()| {
            link_tmpfile(
                fd.as_fd(),
                tmpfile.as_deref(),
                &path,
                LinkTmpfileFlags::empty(),
            )
            .map_err(|e| log_error_errno!(e, "Failed to link file"))
        });
    if written.is_err()
        && let Some(t) = &tmpfile
    {
        let _ = nix::unistd::unlink(t.as_str());
    }
    written?;

    let mut key = format_key(&seed.0, n, args.interval);
    let r = show_key(args, &path, &machine.to_string(), &key);
    string_erase(&mut key);
    r
}

fn show_key(args: &Args, path: &str, machine: &str, key: &str) -> Result {
    let mut format = args.json_format_flags;

    if (!on_tty() || args.quiet) && !format.enabled() {
        // Nobody is there to read an explanation.
        println!("{key}");
        return Ok(());
    }

    let hn = hostname_cleanup(&gethostname_malloc());

    if format.enabled() {
        if format.intersects(FormatFlags::SSE | FormatFlags::SEQ) {
            log_debug!(
                "Specified --output={} with --setup-keys, migrating to --output=json.",
                if format.contains(FormatFlags::SSE) {
                    "json-sse"
                } else {
                    "json-seq"
                }
            );
            format.remove(FormatFlags::SSE | FormatFlags::SEQ);
            format |= FormatFlags::NEWLINE;
        }
        let v = Builder::new()
            .string("machine", machine)
            .string("hostname", hn.as_str())
            .string("path", path)
            .string("key", key)
            .build();
        return dump_stdout(Some(&v), format)
            .map_err(|e| log_error_errno!(e, "Failed to dump json object"));
    }

    let (on, off) = (ansi_highlight(), ansi_normal());
    eprint!(
        "\nNew keys have been generated for host {hn}/{machine}.\n\
         \n\
         The {on}secret sealing key{off} has been written to the following local file.\n\
         This key file is automatically updated when the sealing key is advanced.\n\
         It should not be used on multiple hosts.\n\
         \n\
         \t{path}\n\
         \n\
         The sealing key is automatically changed every {}.\n\
         \n\
         Please write down the following {on}secret verification key{off}. It should be stored\n\
         in a safe location and should not be saved locally on disk.\n\
         \n\t{}",
        format_timespan(args.interval, 0),
        ansi_highlight_red()
    );
    println!("{key}");
    eprint!("{off}");

    let mut url = format!("fss://{key}?machine={machine};hostname={hn}");
    let _ = print_qrcode(
        &mut std::io::stderr(),
        Some("Scan the verification key to transfer it to another device"),
        &url,
    );
    string_erase(&mut url);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_have_dashes_after_three_bytes() {
        let seed = [0, 1, 2, 3, 0xfe, 0xff, 6];
        assert_eq!(
            format_key(&seed, 0x1a2b, 900_000_000),
            "000102-03feff-06/1a2b-35a4e900"
        );
    }
}
