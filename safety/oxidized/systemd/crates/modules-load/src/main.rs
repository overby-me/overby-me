//! systemd-modules-load: `src/modules-load/modules-load.c`

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::fs::File;
use std::io::{BufReader, ErrorKind};
use std::os::fd::AsFd;
use std::process::ExitCode;
use std::sync::{Mutex, PoisonError};
use std::thread;

use indexmap::IndexSet;
use nix::sys::signal::SigSet;
use nix::sys::stat::{Mode, umask};
use sd_basic::conf_files::{ConfFile, ConfFilesFlags, conf_files_list_strv_full};
use sd_basic::constants::conf_paths;
use sd_basic::cpu_set_util::cpus_online;
use sd_basic::env_util::secure_getenv;
use sd_basic::errno::errno_of;
use sd_basic::fd_util::format_proc_fd_path;
use sd_basic::fileio::{LONG_LINE_MAX, read_stripped_line, search_and_fopen};
use sd_basic::module_util::{module_load_and_warn, module_setup_context};
use sd_basic::parse_util::safe_atou;
use sd_basic::proc_cmdline::{
    ProcCmdlineFlags, proc_cmdline_key_streq, proc_cmdline_parse, proc_cmdline_value_missing,
};
use sd_basic::strv::strv_split_and_extend;
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_info, log_warning_errno};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION};
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

const MODULE_NAME_MAX_LEN: usize = 4096;

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-modules-load"],
    abstract_: "Load statically configured kernel modules.",
    argspec: &["[CONFIGURATION FILE…]"],
    man_pages: &["systemd-modules-load.service(8)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[HELP, VERSION, INTROSPECT_CLI];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// In the order of the configuration, which is also that of loading with a single thread. That helps
/// to find out about races between modules.
type Modules = IndexSet<String>;

fn append_module(modules: &mut Modules, module: &str) -> Result {
    if module.len() > MODULE_NAME_MAX_LEN {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Module name max length exceeded ({MODULE_NAME_MAX_LEN}): {module}"
        ));
    }
    // To kmod both are the same.
    modules.insert(module.replace('-', "_"));
    Ok(())
}

fn apply_file(f: File, filename: &str, modules: &mut Modules) -> Result {
    log_debug!("apply: {filename}");
    let mut f = BufReader::new(f);
    let mut ret = Ok(());
    while let Some(line) = read_stripped_line(&mut f, LONG_LINE_MAX)
        .map_err(|e| log_error_errno!(e, "Failed to read file '{filename}'"))?
    {
        if !line.is_empty() && !line.starts_with(['#', ';']) {
            ret = ret.and(append_module(modules, &line));
        }
    }
    ret
}

fn apply_file_from_path(path: &str, modules: &mut Modules) -> Result {
    let (f, pp) = search_and_fopen(path, None, &conf_paths("modules-load.d"))
        .map_err(|e| log_error_errno!(e, "Failed to open {path}"))?;
    apply_file(f, &pp, modules)
}

fn apply_conf_file(c: &ConfFile, modules: &mut Modules) -> Result {
    // Opened only as O_PATH so far. Without a target there is nothing to load.
    let Some(fd) = &c.fd else { return Ok(()) };
    match File::open(format_proc_fd_path(fd.as_fd())) {
        Ok(f) => apply_file(f, &c.original_path, modules),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(log_error_errno!(
            errno_of(&e),
            "Failed to open {}",
            c.original_path
        )),
    }
}

/// Loads modules until there are none left. Several threads can do this at the same time.
fn run_prober(queue: &Mutex<impl Iterator<Item = String>>) -> Result {
    let ctx = module_setup_context()
        .map_err(|e| log_error_errno!(e, "Failed to initialize libkmod context"))?;
    let mut ret = Ok(());
    loop {
        let module = queue.lock().unwrap_or_else(PoisonError::into_inner).next();
        let Some(module) = module else { return ret };
        match module_load_and_warn(&ctx, &module, true) {
            Err(Errno::ENOENT) => {}
            r => ret = ret.and(r),
        }
    }
}

/// Besides the one we are in.
fn determine_num_worker_threads(n_modules: usize) -> usize {
    if n_modules == 0 {
        return 0;
    }
    let from_environment = secure_getenv("SYSTEMD_MODULES_LOAD_NUM_THREADS").and_then(|e| {
        safe_atou(&e)
            .inspect_err(|_| {
                log_debug!("Invalid value in $SYSTEMD_MODULES_LOAD_NUM_THREADS, ignoring: {e}");
            })
            .ok()
            .filter(|n| *n != u32::MAX)
    });
    let n_threads = match from_environment {
        Some(n) => n as usize,
        // Not all of them on a big machine, to avoid a storm of devices showing up.
        None => match cpus_online() {
            Ok(n) => n.clamp(1, 16),
            Err(e) => {
                log_warning_errno!(e, "Failed to get number of online CPUs, ignoring");
                1
            }
        },
    };
    n_threads.clamp(1, n_modules) - 1
}

fn probe_with_threads(modules: Modules, n_threads: usize) -> Result {
    let queue = Mutex::new(modules.into_iter());
    let worker = || {
        let r = run_prober(&queue);
        log_debug!("No more queued modules, terminate thread");
        r
    };

    log_info!("Using {} probe threads", n_threads + 1);
    thread::scope(|scope| {
        // Signals are for this thread only, the others inherit the mask.
        let saved = SigSet::all().thread_swap_mask(nix::sys::signal::SigmaskHow::SIG_BLOCK);
        let mut workers = Vec::new();
        for i in 0..n_threads {
            match thread::Builder::new().spawn_scoped(scope, worker) {
                Ok(w) => workers.push(w),
                Err(e) => {
                    log_error_errno!(errno_of(&e), "Failed to create worker thread {i}");
                    break;
                }
            }
        }
        if let Err(e) = saved.and_then(|s| s.thread_set_mask()) {
            log_warning_errno!(e, "Failed to restore signal mask, ignoring");
        }

        let ret = worker();
        workers
            .into_iter()
            .fold(ret, |ret, w| ret.and(w.join().unwrap_or(Err(Errno::EIO))))
    })
}

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Vec<String>>> {
    let mut opts = CLI.option_parser(argv);
    // Each of the options is the last thing we do.
    match opts.option_parse()? {
        None => Ok(Some(opts.args())),
        Some("help") => CLI.command_print_help(None).map(|_| None),
        Some("version") => {
            sd_shared::build::version();
            Ok(None)
        }
        Some(_) => CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
    }
}

fn modules_of_kernel_command_line() -> Vec<String> {
    let mut modules = Vec::new();
    let r = proc_cmdline_parse(
        |key: &str, value: Option<&str>| {
            if proc_cmdline_key_streq(key, "modules_load")
                && !proc_cmdline_value_missing(key, value)
                && let Some(value) = value
            {
                strv_split_and_extend(&mut modules, value, Some(","), true).map_err(|e| {
                    log_error_errno!(
                        e,
                        "Failed to parse modules_load= kernel command line option"
                    )
                })?;
            }
            Ok(())
        },
        ProcCmdlineFlags::STRIP_RD_PREFIX,
    );
    if let Err(e) = r {
        log_warning_errno!(e, "Failed to parse kernel command line, ignoring");
    }
    modules
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };
    log_setup();
    umask(Mode::from_bits_truncate(0o022));

    let proc_cmdline_modules = modules_of_kernel_command_line();
    let mut modules = Modules::new();
    let mut ret = Ok(());
    if args.is_empty() {
        for m in &proc_cmdline_modules {
            ret = ret.and(append_module(&mut modules, m));
        }
        let flags = ConfFilesFlags::REGULAR | ConfFilesFlags::FILTER_MASKED | ConfFilesFlags::WARN;
        match conf_files_list_strv_full(Some(".conf"), None, flags, &conf_paths("modules-load.d")) {
            Ok(files) => {
                for c in &files {
                    ret = ret.and(apply_conf_file(c, &mut modules));
                }
            }
            Err(e) => {
                ret = ret.and(Err(log_error_errno!(
                    e,
                    "Failed to enumerate modules-load.d files"
                )));
            }
        }
    } else {
        for path in &args {
            ret = ret.and(apply_file_from_path(path, &mut modules));
        }
    }

    let n_threads = determine_num_worker_threads(modules.len());
    let r = if n_threads == 0 {
        log_debug!("Single-threaded probe");
        run_prober(&Mutex::new(modules.into_iter()))
    } else {
        probe_with_threads(modules, n_threads)
    };
    ret.and(r).map(|()| 0)
}

fn main() -> ExitCode {
    main_function(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modules_are_listed_once_and_in_order() {
        let mut modules = Modules::new();
        for m in ["snd-pcm", "loop", "snd_pcm", "brd", "loop"] {
            append_module(&mut modules, m).unwrap();
        }
        assert!(modules.iter().eq(["snd_pcm", "loop", "brd"]));
        let long = "x".repeat(MODULE_NAME_MAX_LEN + 1);
        assert_eq!(append_module(&mut modules, &long), Err(Errno::EINVAL));
        assert_eq!(append_module(&mut modules, &long[1..]), Ok(()));
    }

    #[test]
    fn comments_and_empty_lines_are_skipped() {
        let mut f = tempfile::tempfile().unwrap();
        let text = "# comment\n; another\n\n  loop  \nbrd";
        std::io::Write::write_all(&mut f, text.as_bytes()).unwrap();
        std::io::Seek::rewind(&mut f).unwrap();
        let mut modules = Modules::new();
        apply_file(f, "test", &mut modules).unwrap();
        assert!(modules.iter().eq(["loop", "brd"]));
    }
}
