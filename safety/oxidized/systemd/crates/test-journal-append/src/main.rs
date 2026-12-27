//! test-journal-append: `src/libsystemd/sd-journal/test-journal-append.c`
//!
//! Flips bits in a journal file and appends to it. Only a crash is a failure.

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::os::unix::fs::FileExt;
use std::process::ExitCode;

use sd_basic::chattr_util::chattr_path;
use sd_basic::errno::errno_of;
use sd_basic::id128::sd_id128_get_machine;
use sd_basic::log::{LOG_DEBUG, log_set_max_level};
use sd_basic::parse_util::safe_atou64;
use sd_basic::random_util::random_u64;
use sd_basic::time::DualTimestamp;
use sd_basic::tmpfile_util::mkdtemp_malloc;
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_info, log_info_errno, log_notice};
use sd_journal::journal_file::{
    JournalFile, JournalFileFlags, journal_file_append_entry, journal_file_open,
};
use sd_journal::journal_file_util::journal_file_offline_close;
use sd_journal::mmap_cache::{MMapCache, mmap_cache_new};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function_with_positive_failure};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, option_long};
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

const EXIT_TEST_SKIP: i32 = 77;
const FS_NOCOW_FL: u32 = 0x0080_0000;

struct TempDir(String);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open_journal(m: &MMapCache) -> Result<JournalFile> {
    let flags = libc::O_RDWR | libc::O_CREAT;
    journal_file_open(
        None,
        Some("system.journal"),
        flags,
        JournalFileFlags::COMPRESS,
        0o644,
        u64::MAX,
        None,
        m,
        None,
    )
}

fn journal_append_message(mj: &mut JournalFile, message: &str) -> Result {
    journal_file_append_entry(
        mj,
        Some(&DualTimestamp::now()),
        None,
        &[message.as_bytes()],
        None,
        None,
    )
    .map(drop)
}

fn journal_corrupt_and_append(start_offset: Option<u64>, step: u64) -> Result<i32> {
    let mmap_cache = mmap_cache_new();

    // journal_file_open() requires a valid machine ID.
    if sd_id128_get_machine().is_err() {
        log_notice!("test-journal-append: No valid machine ID found, skipping tests.");
        return Ok(EXIT_TEST_SKIP);
    }

    let tempdir = TempDir(mkdtemp_malloc(Some("/tmp/journal-append-XXXXXX"))?);
    nix::unistd::chdir(tempdir.0.as_str())?;
    let _ = chattr_path(&tempdir.0, FS_NOCOW_FL, FS_NOCOW_FL);

    log_debug!("Opening journal {}/system.journal", tempdir.0);

    let mut mj =
        open_journal(&mmap_cache).map_err(|e| log_error_errno!(e, "Failed to open the journal"))?;

    for i in 0..10 {
        journal_append_message(&mut mj, &format!("MESSAGE=Initial message {i}"))
            .map_err(|e| log_error_errno!(e, "Failed to write to the journal"))?;
    }

    let end = mj.last_stat.st_size as u64;
    let start = start_offset.unwrap_or_else(|| random_u64() % end);

    // With this a failure can be reproduced.
    log_info!("Start offset: {start}, corrupt-step: {step}");

    if start >= end {
        let e = log_error_synthetic!(
            Errno::EINVAL,
            "Start offset >= journal size, can't continue"
        );
        journal_file_offline_close(mj);
        return Err(e);
    }

    let mut offset = start;
    while offset < end {
        // Flip a bit in the journal file.
        let file = std::fs::File::from(mj.fd.try_clone().map_err(|e| errno_of(&e))?);
        let mut b = [0];
        file.read_exact_at(&mut b, offset)
            .map_err(|e| errno_of(&e))?;
        b[0] |= 0x1;
        file.write_all_at(&b, offset).map_err(|e| errno_of(&e))?;
        drop(file);

        // Close and reopen the journal, to flush all caches and map the corrupted file again.
        journal_file_offline_close(mj);
        mj = match open_journal(&mmap_cache) {
            Ok(f) => f,
            Err(e) => {
                // If it is corrupted enough, especially the header, it is refused, which is fine.
                log_info_errno!(e, "Failed to reopen the journal");
                return Ok(0);
            }
        };

        if let Err(e) = journal_append_message(&mut mj, &format!("MESSAGE=Hello world {offset}")) {
            // As it is if nothing can be written to it.
            log_info_errno!(e, "Failed to write to the journal");
            break;
        }
        offset = offset.saturating_add(step);
    }

    journal_file_offline_close(mj);
    Ok(0)
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["test-journal-append"],
    abstract_: "Append entries to journal files and check corruption handling.",
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    option_long(
        "start-offset",
        "OFFSET",
        "Offset at which to start corrupting the journal (default: random offset is picked, unless --sequential is used - in that case we use 0 + iteration)",
    ),
    option_long(
        "iterations",
        "ITER",
        "Number of iterations to perform before exiting (default: 100)",
    ),
    option_long(
        "corrupt-step",
        "STEP",
        "Corrupt every n-th byte starting from OFFSET (default: 31)",
    ),
    option_long("iteration-step", "STEP", "Iteration step (default: 1)"),
    option_long(
        "sequential",
        "",
        "Go through offsets sequentially instead of picking a random one on each iteration. Goes through offsets [OFFSET, ITER) if --start-offset= is used, [0, ITER) otherwise (default: false)",
    ),
    option_long(
        "run-one",
        "OFFSET",
        "Single shot mode for reproducing issues. Takes the same offset as --start-offset= and does only one iteration",
    ),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

fn run(argv: Vec<OsString>) -> Result<i32> {
    let mut start_offset = None;
    let mut iterations = 100;
    let mut iteration_step = 1u64;
    let mut corrupt_step = 31;
    let mut sequential = false;
    let mut run_one = false;

    log_set_max_level(LOG_DEBUG);
    log_setup();

    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        let number = |opts: &str, what: &str| {
            safe_atou64(opts).map_err(|e| log_error_errno!(e, "Invalid {what}"))
        };
        match c {
            "help" => return CLI.command_print_help(None).map(|_| 0),
            "start-offset" => start_offset = Some(number(opts.arg(), "starting offset")?),
            "iterations" => iterations = number(opts.arg(), "value for iterations")?,
            "corrupt-step" => corrupt_step = number(opts.arg(), "value for corrupt-step")?,
            "iteration-step" => iteration_step = number(opts.arg(), "value for iteration-step")?,
            "sequential" => sequential = true,
            "run-one" => {
                start_offset = Some(number(opts.arg(), "offset")?);
                run_one = true;
            }
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| 0),
            // The table has no others.
            _ => return Err(Errno::EINVAL),
        }
    }

    if run_one {
        return journal_corrupt_and_append(start_offset, corrupt_step);
    }

    for i in 0..iterations {
        log_info!("Iteration #{i}, step: {iteration_step}");

        let offset = sequential.then(|| {
            start_offset
                .unwrap_or(0)
                .wrapping_add(i.wrapping_mul(iteration_step))
        });
        let r = journal_corrupt_and_append(offset, corrupt_step)?;
        if r != 0 {
            return Ok(r);
        }
    }
    Ok(0)
}

fn main() -> ExitCode {
    main_function_with_positive_failure(run)
}
