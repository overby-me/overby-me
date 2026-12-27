//! `src/shared/tsm-report.c`: attestation reports of a confidential virtual machine's security module, from
//! configfs-tsm.

use std::os::fd::{AsFd, BorrowedFd};

use nix::fcntl::{OFlag, open, openat};
use nix::sys::stat::Mode;
use nix::unistd::{UnlinkatFlags, getpid, unlinkat};
use sd_basic::fileio::{
    WriteStringFileFlags, read_full_file_at, read_one_line_file_at, write_string_file_at,
};
use sd_basic::fs_util::open_mkdir_at;
use sd_basic::id128::sd_id128_randomize;
use sd_basic::io_util::loop_write;
use sd_basic::log::LOG_DEBUG;
use sd_basic::parse_util::{safe_atou, safe_atou64};
use sd_basic::{Errno, Result, log_debug_errno};

use crate::log_full_synthetic;

const TSM_REPORT_PATH: &str = "/sys/kernel/config/tsm/report";

pub const TSM_REPORT_DATA_SIZE: usize = 64;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TsmReportOptions {
    /// For example the VMPL of SEV-SNP. The lowest one that is allowed if unset.
    pub privlevel: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TsmReport {
    /// For example "sev_guest" or "tdx_guest"
    pub provider: String,
    pub outblob: Vec<u8>,
    /// Empty if there is none, for example the certificate table of SEV.
    pub auxblob: Vec<u8>,
    pub manifestblob: Vec<u8>,
}

fn read_generation(entry_fd: BorrowedFd<'_>) -> Result<u64> {
    let s = read_one_line_file_at(entry_fd, "generation")
        .map_err(|e| log_debug_errno!(e, "Failed to read 'generation' attribute"))?;
    safe_atou64(&s).map_err(|e| log_debug_errno!(e, "Failed to parse 'generation' attribute"))
}

fn acquire_privlevel(entry_fd: BorrowedFd<'_>, requested: Option<u32>) -> Result<Option<u32>> {
    let floor = match read_one_line_file_at(entry_fd, "privlevel_floor") {
        Ok(floor) => safe_atou(&floor)
            .map_err(|e| log_debug_errno!(e, "Failed to parse 'privlevel_floor' attribute"))?,
        Err(Errno::ENOENT) if requested.is_none() => return Ok(None),
        Err(Errno::ENOENT) => {
            return Err(log_full_synthetic!(
                LOG_DEBUG,
                Errno::EINVAL,
                "TSM provider does not support 'privlevel'."
            ));
        }
        Err(e) => {
            return Err(log_debug_errno!(
                e,
                "Failed to read 'privlevel_floor' attribute"
            ));
        }
    };
    match requested {
        Some(privlevel) if privlevel < floor => Err(log_full_synthetic!(
            LOG_DEBUG,
            Errno::EINVAL,
            "Requested privlevel {privlevel} is below the provider's floor {floor}."
        )),
        _ => Ok(Some(requested.unwrap_or(floor))),
    }
}

fn read_optional_blob(entry_fd: BorrowedFd<'_>, name: &str) -> Result<Vec<u8>> {
    match read_full_file_at(entry_fd, name) {
        Err(Errno::ENOENT) => Ok(Vec::new()),
        r => r.map_err(|e| log_debug_errno!(e, "Failed to read '{name}' attribute")),
    }
}

fn tsm_report_fill(
    entry_fd: BorrowedFd<'_>,
    report_data: &[u8],
    options: &TsmReportOptions,
) -> Result<TsmReport> {
    let privlevel = acquire_privlevel(entry_fd, options.privlevel)?;
    // The kernel counts every write, so that one can see whether somebody else has changed the entry.
    let mut generation = read_generation(entry_fd)?;
    if let Some(privlevel) = privlevel {
        let flags = WriteStringFileFlags::DISABLE_BUFFER;
        write_string_file_at(entry_fd, "privlevel", &privlevel.to_string(), flags)
            .map_err(|e| log_debug_errno!(e, "Failed to write 'privlevel' attribute"))?;
        generation += 1;
    }

    let inblob_fd = openat(
        entry_fd,
        "inblob",
        OFlag::O_WRONLY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| log_debug_errno!(e, "Failed to open 'inblob' attribute"))?;
    loop_write(inblob_fd.as_fd(), report_data)
        .map_err(|e| log_debug_errno!(e, "Failed to write 'inblob' attribute"))?;
    // The attribute is set when the file is closed.
    drop(inblob_fd);
    generation += 1;

    let mut report = TsmReport {
        outblob: read_full_file_at(entry_fd, "outblob")
            .map_err(|e| log_debug_errno!(e, "Failed to read 'outblob' attribute"))?,
        provider: read_one_line_file_at(entry_fd, "provider")
            .map_err(|e| log_debug_errno!(e, "Failed to read 'provider' attribute"))?,
        ..Default::default()
    };
    if report.outblob.is_empty() {
        return Err(log_full_synthetic!(
            LOG_DEBUG,
            Errno::ENODATA,
            "TSM provider '{}' returned an empty 'outblob'; no attestation report available.",
            report.provider
        ));
    }
    report.auxblob = read_optional_blob(entry_fd, "auxblob")?;
    report.manifestblob = read_optional_blob(entry_fd, "manifestblob")?;

    let generation_now = read_generation(entry_fd)?;
    if generation_now != generation {
        return Err(log_full_synthetic!(
            LOG_DEBUG,
            Errno::EBUSY,
            "TSM report generation changed during acquisition ({generation_now} != {generation}), concurrent access?"
        ));
    }
    Ok(report)
}

/// `EOPNOTSUPP` or `ENXIO` if there is no such module.
pub fn tsm_report_acquire(report_data: &[u8], options: &TsmReportOptions) -> Result<TsmReport> {
    if report_data.is_empty() {
        return Err(log_full_synthetic!(
            LOG_DEBUG,
            Errno::EINVAL,
            "Report data can't be empty"
        ));
    }
    if report_data.len() != TSM_REPORT_DATA_SIZE {
        return Err(log_full_synthetic!(
            LOG_DEBUG,
            Errno::EINVAL,
            "Report data must be {TSM_REPORT_DATA_SIZE} bytes."
        ));
    }

    let flags = OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_RDONLY;
    let report_fd = open(TSM_REPORT_PATH, flags, Mode::empty()).map_err(|e| match e {
        Errno::ENOENT => log_full_synthetic!(
            LOG_DEBUG,
            Errno::EOPNOTSUPP,
            "configfs-tsm interface not available at {TSM_REPORT_PATH}."
        ),
        e => log_debug_errno!(e, "Failed to open {TSM_REPORT_PATH}"),
    })?;
    let name = format!("systemd-report-{}-{}", getpid(), sd_id128_randomize());
    let flags = OFlag::O_EXCL | OFlag::O_RDONLY | OFlag::O_CLOEXEC;
    let entry_fd = open_mkdir_at(report_fd.as_fd(), &name, flags, 0o700)
        .map_err(|e| log_debug_errno!(e, "Failed to create TSM report entry"))?;

    let r = tsm_report_fill(entry_fd.as_fd(), report_data, options);
    if let Err(e) = unlinkat(&report_fd, name.as_str(), UnlinkatFlags::RemoveDir) {
        log_debug_errno!(e, "Failed to remove TSM report entry '{name}', ignoring");
    }
    r
}
