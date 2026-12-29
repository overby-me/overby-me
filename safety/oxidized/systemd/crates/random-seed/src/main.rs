//! systemd-random-seed: `src/random-seed/random-seed-tool.c`

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::process::ExitCode;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, fstat, umask};
use nix::unistd::{Whence, ftruncate, lseek};
use sd_basic::errno::{errno_is_not_supported, errno_is_xattr_absent};
use sd_basic::fs_util::fchmod_and_chown;
use sd_basic::id128::sd_id128_get_machine;
use sd_basic::initrd_util::in_first_boot;
use sd_basic::io_util::{loop_read, loop_write};
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_WARNING};
use sd_basic::mkdir::mkdir_parents;
use sd_basic::parse_util::parse_boolean;
use sd_basic::random_util::{RANDOM_POOL_SIZE_MAX, random_pool_size, random_write_entropy};
use sd_basic::sha256::Sha256;
use sd_basic::sync_util::fsync_full;
use sd_basic::xattr_util::getxattr_at_bool;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error_errno,
    log_full_errno, log_notice, log_warning_errno,
};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION};
use sd_shared::verbs::{Cli, CommandDescription, Item, VERB_ANY, VerbFlags, command, verb};
use sd_varlink::json::FormatFlags;

const RANDOM_SEED: &str = "/var/lib/systemd/random-seed";
const CREDITABLE: &str = "user.random-seed-creditable";
const CREDITABLE_C: &std::ffi::CStr = c"user.random-seed-creditable";

#[derive(Clone, Copy, PartialEq, Eq)]
enum SeedAction {
    Load,
    Save,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CreditEntropy {
    NoWay,
    YesPlease,
    YesForced,
}

type Action = Option<SeedAction>;

const ITEMS: &[Item<Action>] = &[
    command(CommandDescription {
        names: &["systemd-random-seed"],
        abstract_: "Load and save the system random seed at boot and shutdown.",
        man_pages: &["systemd-random-seed(8)"],
        ..CommandDescription::EMPTY
    }),
    verb(
        |_, _, action| {
            *action = Some(SeedAction::Load);
            Ok(0)
        },
        "load",
        &[],
        VERB_ANY,
        1,
        VerbFlags::empty(),
        "Load a random seed saved on disk into the kernel entropy pool",
    ),
    verb(
        |_, _, action| {
            *action = Some(SeedAction::Save);
            Ok(0)
        },
        "save",
        &[],
        VERB_ANY,
        1,
        VerbFlags::empty(),
        "Save a new random seed on disk",
    ),
];

const OPTIONS: &[Opt] = &[HELP, VERSION, INTROSPECT_CLI];

static CLI: Cli<Action> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

fn may_credit(seed_fd: BorrowedFd) -> CreditEntropy {
    let Some(e) = std::env::var_os("SYSTEMD_RANDOM_SEED_CREDIT") else {
        log_debug!("$SYSTEMD_RANDOM_SEED_CREDIT is not set, not crediting entropy.");
        return CreditEntropy::NoWay;
    };
    let e = e.to_string_lossy();
    if e == "force" {
        log_debug!("$SYSTEMD_RANDOM_SEED_CREDIT is set to 'force', crediting entropy.");
        return CreditEntropy::YesForced;
    }
    match parse_boolean(&e) {
        Ok(true) => {}
        Ok(false) => {
            log_debug!(
                "Crediting entropy is turned off via $SYSTEMD_RANDOM_SEED_CREDIT, not crediting entropy."
            );
            return CreditEntropy::NoWay;
        }
        Err(e) => {
            log_warning_errno!(
                e,
                "Failed to parse $SYSTEMD_RANDOM_SEED_CREDIT, not crediting entropy"
            );
            return CreditEntropy::NoWay;
        }
    }

    match getxattr_at_bool(seed_fd, "", CREDITABLE, 0) {
        Ok(true) => {}
        Ok(false) => {
            log_debug!("Seed file is marked as not creditable, not crediting.");
            return CreditEntropy::NoWay;
        }
        Err(e) if errno_is_xattr_absent(e) => {
            log_debug_errno_field!(e, "Seed file is not marked as creditable, not crediting.");
            return CreditEntropy::NoWay;
        }
        Err(e) => {
            log_warning_errno!(e, "Failed to read extended attribute, ignoring");
            return CreditEntropy::NoWay;
        }
    }

    // "Golden" images may come with an empty /etc, but with a seed that is the same everywhere.
    match in_first_boot() {
        Ok(false) => CreditEntropy::YesPlease,
        Ok(true) => {
            log_debug!("Not crediting entropy, since booted in first-boot mode.");
            CreditEntropy::NoWay
        }
        Err(e) => {
            log_warning_errno!(
                e,
                "Failed to check whether we are in first-boot mode, not crediting entropy"
            );
            CreditEntropy::NoWay
        }
    }
}

/// A file that has more than the kernel needs keeps its size.
fn random_seed_size(seed_fd: BorrowedFd) -> Result<usize> {
    let st = fstat(seed_fd)
        .map_err(|e| log_error_errno!(e, "Failed to stat seed file {RANDOM_SEED}"))?;
    Ok((st.st_size as usize).clamp(random_pool_size(), RANDOM_POOL_SIZE_MAX))
}

/// Protects systems whose image was duplicated together with the seed, which is easily overlooked,
/// while everybody notices if the machine ID is the same.
fn load_machine_id(urandom_fd: BorrowedFd) {
    let mid = match sd_id128_get_machine() {
        Ok(mid) => mid,
        Err(e) => {
            log_debug_errno!(e, "Failed to get machine ID, ignoring");
            return;
        }
    };
    if let Err(e) = random_write_entropy(Some(urandom_fd), &mid.bytes, false) {
        log_debug_errno!(e, "Failed to write machine ID to /dev/urandom, ignoring");
    }
}

fn remove_creditable(seed_fd: BorrowedFd) -> Result {
    let name = CREDITABLE_C.as_ptr();
    // SAFETY: the name is a constant string.
    Errno::result(unsafe { libc::fremovexattr(seed_fd.as_raw_fd(), name) }).map(drop)
}

fn set_creditable(seed_fd: BorrowedFd) -> Result {
    let (name, value) = (CREDITABLE_C.as_ptr(), b"1".as_ptr().cast());
    // SAFETY: the name is a constant string, and the value has the one byte that is read.
    Errno::result(unsafe { libc::fsetxattr(seed_fd.as_raw_fd(), name, value, 1, 0) }).map(drop)
}

/// The length keeps the old and the new seed apart.
fn hash_with_size(state: &mut Sha256, buf: &[u8]) {
    state.process_bytes(buf.len().to_ne_bytes());
    state.process_bytes(buf);
}

/// Returns a hash of the seed, for the next one.
fn load_seed_file(seed_fd: BorrowedFd, urandom_fd: BorrowedFd, seed_size: usize) -> Option<Sha256> {
    let mut buf = vec![0; seed_size];
    match loop_read(seed_fd, &mut buf, false) {
        Ok(0) => {
            log_debug!("Seed file {RANDOM_SEED} not yet initialized, proceeding.");
            return None;
        }
        Ok(k) => buf.truncate(k),
        Err(e) => {
            log_warning_errno!(e, "Failed to read seed from {RANDOM_SEED}");
            return None;
        }
    }
    let mut hash_state = Sha256::new();
    hash_with_size(&mut hash_state, &buf);
    let _ = lseek(seed_fd, 0, Whence::SeekSet);

    let mut lets_credit = may_credit(seed_fd);

    // The same seed must never be credited twice, even if we do not get to write a new one.
    match remove_creditable(seed_fd) {
        Ok(()) => {
            if let Err(e) = fsync_full(seed_fd) {
                log_warning_errno!(
                    e,
                    "Failed to synchronize seed to disk, not crediting entropy"
                );
                if lets_credit == CreditEntropy::YesPlease {
                    lets_credit = CreditEntropy::NoWay;
                }
            }
        }
        Err(e) if errno_is_xattr_absent(e) => {}
        Err(e) => {
            log_warning_errno!(e, "Failed to remove extended attribute, ignoring");
        }
    }

    if let Err(e) =
        random_write_entropy(Some(urandom_fd), &buf, lets_credit != CreditEntropy::NoWay)
    {
        log_warning_errno!(e, "Failed to write seed to /dev/urandom");
    }
    Some(hash_state)
}

fn getrandom(buf: &mut [u8], flags: libc::c_uint) -> Result<usize> {
    // SAFETY: the kernel writes at most as many bytes as there are.
    let n = unsafe { libc::getrandom(buf.as_mut_ptr().cast(), buf.len(), flags) };
    Errno::result(n).map(|n| n as usize)
}

/// Fills the buffer from the pool of the kernel. Returns whether that is good enough to be credited.
/// `synchronous` makes this a barrier: it waits until the pool is initialized.
fn read_new_seed(urandom_fd: BorrowedFd, buf: &mut Vec<u8>, synchronous: bool) -> Result<bool> {
    let mut r = getrandom(buf, libc::GRND_NONBLOCK);
    if r == Err(Errno::EAGAIN) && synchronous {
        log_notice!("Kernel entropy pool is not initialized yet, waiting until it is.");
        r = getrandom(buf, 0);
    }
    match r {
        Ok(k) if k == buf.len() => return Ok(true),
        Ok(_) => log_debug!("Short read from getrandom(), falling back to /dev/urandom."),
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to read random data with getrandom(), falling back to /dev/urandom"
            );
        }
    }
    let k = loop_read(urandom_fd, buf, false)
        .map_err(|e| log_error_errno!(e, "Failed to read new seed from /dev/urandom"))?;
    if k == 0 {
        return Err(log_error_synthetic!(
            Errno::EIO,
            "Got EOF while reading from /dev/urandom."
        ));
    }
    buf.truncate(k);
    Ok(false)
}

fn save_seed_file(
    seed_fd: BorrowedFd,
    urandom_fd: BorrowedFd,
    seed_size: usize,
    synchronous: bool,
    hash_state: Option<Sha256>,
) -> Result {
    fchmod_and_chown(seed_fd, 0o600, 0, 0)
        .map_err(|e| log_error_errno!(e, "Failed to adjust seed file ownership and access mode"))?;

    let mut buf = vec![0; seed_size];
    let getrandom_worked = read_new_seed(urandom_fd, &mut buf, synchronous)?;

    // With the old seed in its hash, the new one cannot have less entropy.
    if let Some(mut hash_state) = hash_state {
        hash_with_size(&mut hash_state, &buf);
        let hash = hash_state.finish();
        let l = buf.len().min(hash.len());
        let start = buf.len() - l;
        buf[start..].copy_from_slice(&hash[..l]);
    }

    loop_write(seed_fd, &buf)
        .map_err(|e| log_error_errno!(e, "Failed to write new random seed file"))?;
    ftruncate(seed_fd, buf.len() as i64)
        .map_err(|e| log_error_errno!(e, "Failed to truncate random seed file"))?;
    fsync_full(seed_fd).map_err(|e| log_error_errno!(e, "Failed to synchronize seed file"))?;

    if getrandom_worked && let Err(e) = set_creditable(seed_fd) {
        let level = if errno_is_not_supported(e) {
            LOG_DEBUG
        } else {
            LOG_WARNING
        };
        log_full_errno!(level, e, "Failed to mark seed file as creditable, ignoring");
    }
    Ok(())
}

fn open_seed(flags: OFlag) -> Result<OwnedFd> {
    open(
        RANDOM_SEED,
        flags | OFlag::O_CLOEXEC | OFlag::O_NOCTTY,
        Mode::from_bits_truncate(0o600),
    )
}

/// Loads the seed, and replaces it at once, so that the next boot gets another one.
fn load(random_fd: BorrowedFd) -> Result {
    load_machine_id(random_fd);

    let (seed_fd, write_seed_file) = match open_seed(OFlag::O_RDWR | OFlag::O_CREAT) {
        Ok(fd) => (fd, true),
        Err(open_rw_error) => match open_seed(OFlag::O_RDONLY) {
            Ok(fd) => (fd, false),
            Err(e) => {
                let missing = e == Errno::ENOENT;
                let level = if missing { LOG_DEBUG } else { LOG_ERR };
                log_full_errno!(
                    level,
                    open_rw_error,
                    "Failed to open {RANDOM_SEED} for writing"
                );
                log_full_errno!(level, e, "Failed to open {RANDOM_SEED} for reading");
                return if missing { Ok(()) } else { Err(e) };
            }
        },
    };
    let seed_fd = seed_fd.as_fd();
    let seed_size = random_seed_size(seed_fd)?;
    let hash_state = load_seed_file(seed_fd, random_fd, seed_size);
    if write_seed_file {
        save_seed_file(seed_fd, random_fd, seed_size, true, hash_state)
    } else {
        Ok(())
    }
}

fn save(random_fd: BorrowedFd) -> Result {
    let seed_fd = open_seed(OFlag::O_WRONLY | OFlag::O_CREAT)
        .map_err(|e| log_error_errno!(e, "Failed to open {RANDOM_SEED}"))?;
    let seed_size = random_seed_size(seed_fd.as_fd())?;
    save_seed_file(seed_fd.as_fd(), random_fd, seed_size, false, None)
}

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Action> {
    let mut opts = CLI.option_parser(argv);
    // Each of the options is the last thing we do.
    match opts.option_parse()? {
        None => {}
        Some("help") => return CLI.command_print_help(None).map(|_| None),
        Some("version") => {
            sd_shared::build::version();
            return Ok(None);
        }
        Some(_) => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
    }
    let mut action = None;
    CLI.dispatch_verb(&opts.args(), &mut action)?;
    Ok(action)
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let Some(action) = parse_argv(argv)? else {
        return Ok(0);
    };
    umask(Mode::from_bits_truncate(0o022));

    mkdir_parents(RANDOM_SEED, 0o755)
        .map_err(|e| log_error_errno!(e, "Failed to create directory {RANDOM_SEED}"))?;
    let flags = OFlag::O_RDWR | OFlag::O_CLOEXEC | OFlag::O_NOCTTY;
    let random_fd = open("/dev/urandom", flags, Mode::empty())
        .map_err(|e| log_error_errno!(e, "Failed to open /dev/urandom"))?;

    match action {
        SeedAction::Load => load(random_fd.as_fd()),
        SeedAction::Save => save(random_fd.as_fd()),
    }
    .map(|()| 0)
}

fn main() -> ExitCode {
    main_function(run)
}
