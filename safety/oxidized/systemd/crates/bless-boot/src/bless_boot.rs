//! systemd-bless-boot: `src/bless-boot/bless-boot.c`
//!
//! The boot loader counts in the name of a boot entry, as `+LEFT-DONE`, how often it was and may still be tried. This
//! renames it once it is known how the boot went.

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::os::fd::AsFd;
use std::process::ExitCode;

use nix::fcntl::{AtFlags, OFlag, open};
use nix::sys::stat::Mode;
use nix::unistd::{AccessFlags, faccessat, syncfs};
use sd_basic::devnum_util::devnum_set_and_equal;
use sd_basic::efivars::{efi_get_variable_path, efi_loader_variable, is_efi_boot};
use sd_basic::fs_util::rename_noreplace;
use sd_basic::parse_util::safe_atou64;
use sd_basic::path_util::{path_find_last_component, path_is_absolute, path_is_normalized};
use sd_basic::sync_util::fsync_parent_at;
use sd_basic::virt::{Virtualization, detect_container};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_error_errno_field, log_info,
    log_warning,
};
use sd_boot_shared::find_esp::{BootPartition, find_esp_and_warn, find_xbootldr_and_warn};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option_long};
use sd_shared::verbs::{
    Cli, CommandDescription, VERB_ANY, VerbFlags, command, verb, verb_default_noarg, verb_noarg,
};
use sd_varlink::json::{self, DispatchField, DispatchFlags, FormatFlags, Value, VariantType};
use sd_varlink::varlink_util::varlink_call_and_log;
use sd_varlink::{Varlink, dispatch_table};

#[macro_use(println)]
extern crate sd_basic;

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option_long(
        "path",
        "PATH",
        "Path to the $BOOT partition (may be used multiple times)",
    ),
    INTROSPECT_CLI,
];

const STATUS_GOOD: usize = 0;
const STATUS_BAD: usize = 1;
const STATUS_INDETERMINATE: usize = 2;

static CLI: Cli<Args> = Cli {
    items: &[
        command(CommandDescription {
            names: &["systemd-bless-boot"],
            abstract_: "Mark the boot process as good or bad.",
            man_pages: &["systemd-bless-boot.service(8)"],
            ..CommandDescription::EMPTY
        }),
        verb(
            verb_help,
            "help",
            &[],
            VERB_ANY,
            VERB_ANY,
            VerbFlags::empty(),
            "",
        ),
        verb_default_noarg(
            verb_status,
            "status",
            "Show status of current boot loader entry",
        ),
        verb_noarg(verb_set, "good", "Mark this boot as good").data(STATUS_GOOD),
        verb_noarg(verb_set, "bad", "Mark this boot as bad").data(STATUS_BAD),
        verb_noarg(verb_set, "indeterminate", "Undo any marking as good or bad")
            .data(STATUS_INDETERMINATE),
    ],
    options: OPTIONS,
};

#[derive(Default)]
struct Args {
    path: Vec<String>,
}

fn verb_help(_: &[String], _: usize, _: &mut Args) -> Result<i32> {
    CLI.command_print_help(None)
}

fn check_support() -> Result {
    if detect_container().is_ok_and(|v| v != Virtualization::None) {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "Marking a boot is not supported in containers."
        ));
    }
    if !is_efi_boot() {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "Marking a boot is only supported on EFI systems."
        ));
    }
    Ok(())
}

/// The partitions to look at, unless the user told.
fn acquire_path(args: &mut Args) -> Result {
    if !args.path.is_empty() {
        return Ok(());
    }
    // This is the only error that was not logged yet.
    let found = |r: Result<BootPartition>| match r {
        Err(Errno::ENOKEY) => Ok(None),
        r => r.map(Some),
    };
    let esp = found(find_esp_and_warn(None, None, Some(false)))?;
    let xbootldr = found(find_xbootldr_and_warn(None, None, Some(false)))?;
    args.path = match (esp, xbootldr) {
        (Some(a), Some(b)) if !devnum_set_and_equal(a.devid, b.devid) => vec![a.path, b.path],
        (Some(a), _) => vec![a.path],
        (None, Some(b)) => vec![b.path],
        (None, None) => {
            return Err(log_error_synthetic!(
                Errno::ENOENT,
                "Couldn't find $BOOT partition. It is recommended to mount it to /boot.\n\
                 Alternatively, use --path= to specify path to mount point."
            ));
        }
    };
    log_debug!(
        "Using {} as boot loader drop-in search path.",
        args.path.join(":")
    );
    Ok(())
}

/// The path of the boot entry, taken apart around the counters.
#[derive(Debug, PartialEq, Eq)]
struct BootCount {
    path: String,
    prefix: String,
    left: u64,
    done: u64,
    suffix: String,
}

/// Takes the digits from the start of `s`, for the counter `name`.
fn parse_digits<'a>(path: &str, s: &'a str, name: &str) -> Result<(u64, &'a str)> {
    let n = s.bytes().take_while(u8::is_ascii_digit).count();
    let (digits, rest) = s.split_at(n);
    if digits.is_empty() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Can't parse empty '{name}' counter from LoaderBootCountPath: {path}"
        ));
    }
    let value = safe_atou64(digits).map_err(|e| {
        log_error_synthetic!(
            e,
            "Failed to parse '{name}' counter from LoaderBootCountPath: {path}"
        )
    })?;
    Ok((value, rest))
}

impl BootCount {
    fn parse(path: String) -> Result<Self> {
        if !path_is_normalized(&path) {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Path read from LoaderBootCountPath is not normalized, refusing: {path}"
            ));
        }
        if !path_is_absolute(&path) {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Path read from LoaderBootCountPath is not absolute, refusing: {path}"
            ));
        }
        let last = path_find_last_component(&path, false, &mut None).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to extract filename from LoaderBootCountPath '{path}'"
            )
        })?;
        let Some(last) = last else {
            return Err(log_error_synthetic!(
                Errno::EADDRNOTAVAIL,
                "LoaderBootCountPath '{path}' refers to the root directory."
            ));
        };
        if last.rest.len() > last.name.len() {
            return Err(log_error_synthetic!(
                Errno::EISDIR,
                "LoaderBootCountPath '{path}' refers to directory path, refusing."
            ));
        }
        let Some(plus) = last.rest.rfind('+') else {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Path read from LoaderBootCountPath does not contain a counter, refusing: {path}"
            ));
        };

        let (left, mut rest) = parse_digits(&path, &last.rest[plus + 1..], "tries left")?;
        let mut done = 0;
        if let Some(e) = rest.strip_prefix('-') {
            (done, rest) = parse_digits(&path, e, "tries done")?;
        }
        if done == 0 {
            log_warning!(
                "The 'tries done' counter is currently at zero. This can't really be, after all we are running, and this boot must hence count as one. Proceeding anyway."
            );
        }
        let prefix = path[..path.len() - last.rest.len() + plus].to_owned();
        let suffix = rest.to_owned();
        Ok(Self {
            path,
            prefix,
            left,
            done,
            suffix,
        })
    }

    /// `None` if boots are not counted.
    fn acquire() -> Result<Option<Self>> {
        match efi_get_variable_path(&efi_loader_variable("LoaderBootCountPath")) {
            Err(Errno::ENOENT) => Ok(None),
            Err(e) => Err(log_error_errno!(
                e,
                "Failed to read LoaderBootCountPath EFI variable"
            )),
            Ok(path) => Self::parse(path).map(Some),
        }
    }

    /// The counters are gone from the name after a good boot. The logs tell how many tries it took.
    fn make_good(&self) -> String {
        format!("{}{}", self.prefix, self.suffix)
    }

    /// Nothing left, but how many tries were done may interest boot loaders.
    fn make_bad(&self) -> String {
        match self.done {
            0 => format!("{}+0{}", self.prefix, self.suffix),
            done => format!("{}+0-{done}{}", self.prefix, self.suffix),
        }
    }
}

fn skip_leading_slash(p: &str) -> &str {
    p.trim_start_matches('/')
}

fn open_boot(p: &str) -> Result<std::os::fd::OwnedFd> {
    let flags = OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_RDONLY;
    open(p, flags, Mode::empty())
}

/// An error, which was logged, is another one than that it does not exist.
fn exists(fd: &impl AsFd, path: &str, message: impl Fn(&str) -> String) -> Result<bool> {
    let name = skip_leading_slash(path);
    match faccessat(fd, name, AccessFlags::F_OK, AtFlags::empty()) {
        Ok(()) => Ok(true),
        Err(Errno::ENOENT) => Ok(false),
        Err(e) => Err(log_error_errno!(e, "{}", message(path))),
    }
}

fn verb_status(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    check_support()?;
    let Some(count) = BootCount::acquire()? else {
        // Neither good nor bad if nobody counts.
        println!("clean");
        return Ok(0);
    };
    acquire_path(args)?;
    let (good, bad) = (count.make_good(), count.make_bad());
    log_debug!(
        "Booted file: {}\nThe same modified for 'good': {good}\nThe same modified for 'bad':  {bad}\n",
        count.path
    );
    log_debug!("Tries left: {}\nTries done: {}\n", count.left, count.done);

    for p in &args.path {
        let fd = match open_boot(p) {
            Err(Errno::ENOENT) => continue,
            r => r.map_err(|e| log_error_errno!(e, "Failed to open $BOOT partition '{p}'"))?,
        };
        // Under its own name the entry was not marked by this boot. Without any tries left it was by one before.
        let unmarked = if count.left == 0 {
            "dirty"
        } else {
            "indeterminate"
        };
        for (path, state) in [(&count.path, unmarked), (&good, "good"), (&bad, "bad")] {
            if exists(&fd, path, |p| format!("Failed to check if '{p}' exists"))? {
                println!("{state}");
                return Ok(0);
            }
        }
    }
    Err(log_error_synthetic!(
        Errno::EBUSY,
        "Couldn't determine boot state."
    ))
}

/// False if the names are the same, and nothing was to be done.
fn rename_in_dir_idempotent(fd: &impl AsFd, from: &str, to: &str) -> Result<bool> {
    let (from, to) = (skip_leading_slash(from), skip_leading_slash(to));
    if from == to {
        faccessat(fd, from, AccessFlags::F_OK, AtFlags::AT_SYMLINK_NOFOLLOW)?;
        return Ok(false);
    }
    rename_noreplace(fd.as_fd(), from, fd.as_fd(), to)?;
    Ok(true)
}

/// kexec does without the boot loader and the EFI stub, so that it says nothing about these.
fn booted_via_kexec() -> Result<bool> {
    struct Runtime {
        kexec_count: u64,
    }
    const TABLE: &[DispatchField<Runtime>] = dispatch_table! { Runtime;
        "KExecCount", VariantType::Unsigned, json::dispatch_uint64, kexec_count, 0;
    };
    let mut link = Varlink::connect_address("/run/systemd/io.systemd.Manager")
        .map_err(|e| log_error_errno!(e, "Failed to connect to service manager"))?;
    let reply = varlink_call_and_log(&mut link, "io.systemd.Manager.Describe", Value::NULL)?;
    let mut runtime = Runtime { kexec_count: 0 };
    json::dispatch(
        reply.get("runtime").unwrap_or(&Value::NULL),
        TABLE,
        DispatchFlags::LOG | DispatchFlags::ALLOW_EXTENSIONS,
        &mut runtime,
    )
    .map_err(|e| e.errno)?;
    Ok(runtime.kexec_count > 0)
}

fn verb_set(argv: &[String], status: usize, args: &mut Args) -> Result<i32> {
    check_support()?;
    if booted_via_kexec()? {
        log_info!("System was booted via kexec, skipping boot entry marking.");
        return Ok(0);
    }
    let Some(count) = BootCount::acquire()? else {
        return Err(log_error_errno_field!(
            Errno::EUNATCH,
            "Not booted with boot counting in effect."
        ));
    };
    acquire_path(args)?;
    let (good, bad) = (count.make_good(), count.make_bad());
    // The second source is for a boot that was marked as something else before.
    let (target, sources) = match status {
        STATUS_GOOD => (&good, [&count.path, &bad]),
        STATUS_BAD => (&bad, [&count.path, &good]),
        _ if count.left == 0 => {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Current boot entry was already marked bad in a previous boot, cannot reset to indeterminate."
            ));
        }
        _ => (&count.path, [&good, &bad]),
    };
    let executed_before = || {
        log_debug!("Operation already executed before, not doing anything.");
        Ok(0)
    };

    'paths: for p in &args.path {
        let fd = open_boot(p)
            .map_err(|e| log_error_errno!(e, "Failed to open $BOOT partition '{p}'"))?;
        let mut sources = sources.into_iter();
        loop {
            let Some(source) = sources.next() else {
                if exists(&fd, target, |p| {
                    format!("Failed to determine if {p} already exists")
                })? {
                    return executed_before();
                }
                continue 'paths;
            };
            match rename_in_dir_idempotent(&fd, source, target) {
                Err(Errno::EEXIST) => return executed_before(),
                Err(Errno::ENOENT) => {}
                Err(e) => {
                    return Err(log_error_errno!(
                        e,
                        "Failed to rename '{source}' to '{target}'"
                    ));
                }
                Ok(true) => {
                    log_debug!("Successfully renamed '{source}' to '{target}'.");
                    break;
                }
                Ok(false) => {
                    log_debug!("Not renaming, as '{source}' already matches target name.");
                    break;
                }
            }
        }

        if let Err(e) = fsync_parent_at(fd.as_fd(), skip_leading_slash(target)) {
            log_debug_errno!(e, "Failed to synchronize image directory, ignoring");
        }
        if let Err(e) = syncfs(&fd) {
            log_debug_errno!(e, "Failed to synchronize $BOOT partition, ignoring");
        }
        log_info!(
            "Marked boot as '{}'. (Boot attempt counter is at {}.)",
            argv.first().map_or("", String::as_str),
            count.done
        );
        return Ok(0);
    }
    Err(log_error_synthetic!(
        Errno::EBUSY,
        "Can't find boot counter source file for '{target}'."
    ))
}

/// The arguments that are left, `None` if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>, args: &mut Args) -> Result<Option<Vec<String>>> {
    let mut opts = CLI.option_parser(argv);
    while let Some(option) = opts.option_parse()? {
        match option {
            "path" => args.path.push(opts.arg().to_owned()),
            "help" => {
                CLI.command_print_help(None)?;
                return Ok(None);
            }
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            _ => {
                CLI.introspect_cli(FormatFlags::OFF)?;
                return Ok(None);
            }
        }
    }
    Ok(Some(opts.args()))
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let mut args = Args::default();
    match parse_argv(argv, &mut args)? {
        Some(rest) => CLI.dispatch_verb(&rest, &mut args),
        None => Ok(0),
    }
}

fn main() -> ExitCode {
    main_function(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters() {
        let c = BootCount::parse("/loader/entries/foo+3-1.conf".into()).unwrap();
        assert_eq!((c.left, c.done), (3, 1));
        assert_eq!(c.make_good(), "/loader/entries/foo.conf");
        assert_eq!(c.make_bad(), "/loader/entries/foo+0-1.conf");

        let c = BootCount::parse("/EFI/Linux/a+b+2.efi".into()).unwrap();
        assert_eq!((c.left, c.done), (2, 0));
        assert_eq!(c.make_good(), "/EFI/Linux/a+b.efi");
        assert_eq!(c.make_bad(), "/EFI/Linux/a+b+0.efi");

        for (path, e) in [
            ("/a/foo.conf", Errno::EINVAL),
            ("/a+3/foo.conf", Errno::EINVAL),
            ("a/foo+3.conf", Errno::EINVAL),
            ("/a/../foo+3.conf", Errno::EINVAL),
            ("/a/foo+.conf", Errno::EINVAL),
            ("/a/foo+3-.conf", Errno::EINVAL),
            ("/a/foo+99999999999999999999.conf", Errno::ERANGE),
            ("/", Errno::EADDRNOTAVAIL),
        ] {
            assert_eq!(BootCount::parse(path.into()), Err(e), "{path}");
        }
    }

    #[test]
    fn renaming() {
        let d = sd_basic::tmpfile_util::mkdtemp_malloc(None).unwrap();
        let fd = open_boot(&d).unwrap();
        std::fs::write(format!("{d}/a"), "").unwrap();
        assert_eq!(rename_in_dir_idempotent(&fd, "/a", "/a"), Ok(false));
        assert_eq!(rename_in_dir_idempotent(&fd, "/a", "/b"), Ok(true));
        assert_eq!(
            rename_in_dir_idempotent(&fd, "/a", "/b"),
            Err(Errno::ENOENT)
        );
        std::fs::write(format!("{d}/a"), "").unwrap();
        assert_eq!(
            rename_in_dir_idempotent(&fd, "/a", "/b"),
            Err(Errno::EEXIST)
        );
        std::fs::remove_dir_all(&d).unwrap();
    }
}
