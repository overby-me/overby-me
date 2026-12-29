//! `src/coredump/coredumpctl-core.c`

use sd_basic::stdio::stdout;
use std::fs::File;
use std::io::stderr;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use nix::fcntl::OFlag;
use nix::unistd::unlink;
use sd_basic::ansi_color::on_tty;
use sd_basic::chase::{ChaseFlags, chase};
use sd_basic::copy::{CopyFlags, copy_bytes};
use sd_basic::errno::errno_of;
use sd_basic::fd_util::fd_reopen;
use sd_basic::fs_util::var_tmp_dir;
use sd_basic::io_util::loop_write;
use sd_basic::tmpfile_util::mkostemp_safe;
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_error_errno_field, log_notice};
use sd_compress::{Compression, compression_from_filename, decompress_stream};
use sd_journal::sd_journal::{
    Journal, sd_journal_get_data, sd_journal_previous, sd_journal_set_data_threshold,
};
use sd_shared::log_error_synthetic;

use crate::Args;
use crate::coredumpctl_info::print_entry;
use crate::coredumpctl_journal::{acquire_journal, focus};
use crate::coredumpctl_util::retrieve;

/// A file that is deleted when this is dropped.
pub struct TemporaryCore(pub String);

impl Drop for TemporaryCore {
    fn drop(&mut self) {
        let _ = unlink(self.0.as_str());
    }
}

/// Where a debugger finds the core file.
pub enum Core {
    Stored(String),
    Temporary(TemporaryCore),
}

impl Core {
    pub fn path(&self) -> &str {
        match self {
            Core::Stored(path) => path,
            Core::Temporary(t) => &t.0,
        }
    }
}

fn coredump_open_tmpfile() -> Result<(OwnedFd, TemporaryCore)> {
    let vt = var_tmp_dir()
        .map_err(|e| log_error_errno!(e, "Failed to acquire temporary directory path"))?;
    let (fd, path) = mkostemp_safe(&format!("{vt}/coredump-XXXXXX"))
        .map_err(|e| log_error_errno!(e, "Failed to create temporary file"))?;
    log_debug!("Created temporary file {path}");
    Ok((fd, TemporaryCore(path)))
}

/// Has `write` write to `fd`, or else to a new temporary file.
fn write_core(
    fd: Option<BorrowedFd<'_>>,
    write: impl FnOnce(BorrowedFd<'_>) -> Result,
) -> Result<Option<Core>> {
    if let Some(fd) = fd {
        return write(fd).map(|()| None);
    }
    let (fdt, temp) = coredump_open_tmpfile()?;
    write(fdt.as_fd())?;
    Ok(Some(Core::Temporary(temp)))
}

fn acquire_core_from_journal(j: &mut Journal, fd: Option<BorrowedFd<'_>>) -> Result<Option<Core>> {
    write_core(fd, |fd| {
        // All of it.
        sd_journal_set_data_threshold(j, 0);
        let data = sd_journal_get_data(j, "COREDUMP").map_err(|e| match e {
            Errno::ENOENT => log_error_errno_field!(
                e,
                "Coredump entry has no core attached (neither internally in the journal nor externally on \
                 disk)."
            ),
            e => log_error_errno!(e, "Failed to retrieve COREDUMP field"),
        })?;
        let data = data.strip_prefix(b"COREDUMP=").ok_or(Errno::EBADMSG)?;
        loop_write(fd, data).map_err(|e| log_error_errno!(e, "Failed to write core"))
    })
}

/// Writes the core file to `fd`. Without one it returns where the core file is, which may be a temporary file.
pub fn acquire_core(
    args: &Args,
    j: &mut Journal,
    fd: Option<BorrowedFd<'_>>,
) -> Result<Option<Core>> {
    let data = match sd_journal_get_data(j, "COREDUMP_FILENAME") {
        Err(Errno::ENOENT) => return acquire_core_from_journal(j, fd),
        r => r.map_err(|e| log_error_errno!(e, "Failed to retrieve COREDUMP_FILENAME field"))?,
    };
    let filename = retrieve(&data, "COREDUMP_FILENAME").unwrap_or_default();

    let root = args.root.as_deref();
    let chased = chase(
        &filename,
        root,
        ChaseFlags::PREFIX_ROOT | ChaseFlags::MUST_BE_REGULAR,
    )
    .map_err(|e| {
        log_error_errno!(
            e,
            "Failed to chase '{}{filename}'",
            root.unwrap_or_default()
        )
    })?;
    let path = chased.path;
    let fdf = chased.fd.ok_or(Errno::EBADF)?;

    let c = compression_from_filename(&path);
    if c == Compression::None {
        let Some(fd) = fd else {
            return Ok(Some(Core::Stored(path)));
        };
        copy_bytes(fdf.as_fd(), fd, u64::MAX, CopyFlags::empty())
            .map_err(|e| log_error_errno!(e, "Failed to dump '{path}'"))?;
        return Ok(None);
    }

    let fdf = fd_reopen(fdf.as_fd(), OFlag::O_RDONLY | OFlag::O_CLOEXEC)
        .map_err(|e| log_error_errno!(e, "Failed to open '{path}'"))?;
    write_core(fd, |fd| {
        decompress_stream(c, fdf.as_fd(), fd, u64::MAX)
            .map_err(|e| log_error_errno!(e, "Failed to decompress '{path}'"))
    })
}

pub fn verb_dump_core(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    if args.field.is_some() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Option --field/-F only makes sense with list"
        ));
    }
    let mut j = acquire_journal(args, argv.get(1..).unwrap_or_default())?;
    focus(&mut j)?;

    let f = match &args.output {
        Some(output) => Some(File::create(output).map_err(|e| {
            log_error_errno!(errno_of(&e), "Failed to open \"{output}\" for writing")
        })?),
        None if on_tty() => {
            return Err(log_error_synthetic!(
                Errno::ENOTTY,
                "Refusing to dump core to tty (use shell redirection or specify --output)."
            ));
        }
        None => None,
    };

    if f.is_some() {
        let _ = print_entry(args, &mut stdout(), &mut j, false, None);
    } else {
        let _ = print_entry(args, &mut stderr(), &mut j, false, None);
    }
    let stdout = stdout();
    acquire_core(
        args,
        &mut j,
        Some(f.as_ref().map_or(stdout.as_fd(), AsFd::as_fd)),
    )?;

    if sd_journal_previous(&mut j) == Ok(true) && !args.quiet {
        log_notice!("More than one entry matches, ignoring rest.");
    }
    Ok(0)
}
