//! `src/analyze/analyze-syscall-filter.c`

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{BufReader, Write};

use sd_basic::ansi_color::{ansi_highlight, ansi_normal, ansi_underline};
use sd_basic::errno::errno_of;
use sd_basic::fileio::{LONG_LINE_MAX, read_line};
use sd_basic::log::{LOG_DEBUG, LOG_WARNING};
use sd_basic::seccomp_util::syscall_filter_set_find;
use sd_basic::syscall_filter_sets::{SYSCALL_FILTER_SETS, SyscallFilterSet};
use sd_basic::{Errno, Result, log_error_errno, log_full_errno, log_notice_errno};
use sd_shared::log_error_synthetic;
use sd_shared::pager::pager_open;

use crate::analyze::Args;

/// The name of the set with everything.
const KNOWN: &str = "@known";

/// These have other names in the kernel than outside of it, for historical reasons.
const KERNEL_NAMES: &[&str] = &["newuname", "newfstat", "newstat", "newlstat", "sysctl"];

/// The available tracing events have one for every system call, which is good enough here.
fn load_kernel_syscalls() -> Result<BTreeSet<String>> {
    let f = File::open("/sys/kernel/tracing/available_events")
        .or_else(|_| File::open("/sys/kernel/debug/tracing/available_events"))
        .map_err(|e| {
            let e = errno_of(&e);
            let level = if matches!(e, Errno::EPERM | Errno::EACCES | Errno::ENOENT) {
                LOG_DEBUG
            } else {
                LOG_WARNING
            };
            log_full_errno!(level, e, "Can't read open tracefs' available_events file")
        })?;

    let mut f = BufReader::new(f);
    let mut syscalls = BTreeSet::new();
    while let Some(line) = read_line(&mut f, LONG_LINE_MAX)
        .map_err(|e| log_error_errno!(e, "Failed to read system call list"))?
    {
        if let Some(e) = line.strip_prefix("syscalls:sys_enter_")
            && !KERNEL_NAMES.contains(&e)
        {
            syscalls.insert(e.to_string());
        }
    }
    Ok(syscalls)
}

/// The system calls of the set, without the names of other sets.
fn members(set: &SyscallFilterSet) -> impl Iterator<Item = &'static str> {
    set.items().filter(|sc| !sc.starts_with('@'))
}

fn dump_syscall_filter(set: &SyscallFilterSet) {
    println!(
        "{}{}{}\n    # {}",
        ansi_highlight(),
        set.name,
        ansi_normal(),
        set.help
    );
    for syscall in set.items() {
        let underline = if syscall.starts_with('@') {
            ansi_underline()
        } else {
            ""
        };
        println!("    {underline}{syscall}{}", ansi_normal());
    }
}

fn show_rest(title: &str, explanation: &str, syscalls: &BTreeSet<String>) {
    if syscalls.is_empty() {
        return;
    }
    println!(
        "\n# {}{title}{} ({explanation}):",
        ansi_highlight(),
        ansi_normal()
    );
    for syscall in syscalls {
        println!("#   {syscall}");
    }
}

pub fn verb_syscall_filters(argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    pager_open(args.pager_flags);

    if argv.len() > 1 {
        for (i, name) in argv.iter().enumerate().skip(1) {
            if i > 1 {
                println!();
            }
            let Some(set) = syscall_filter_set_find(name) else {
                // The error has to come after the output.
                let _ = sd_basic::stdio::stdout().flush();
                return Err(log_error_synthetic!(
                    Errno::ENOENT,
                    "Filter set \"{name}\" not found."
                ));
            };
            dump_syscall_filter(set);
        }
        return Ok(0);
    }

    let mut known: BTreeSet<String> = SYSCALL_FILTER_SETS
        .iter()
        .filter(|s| s.name == KNOWN)
        .flat_map(members)
        .map(Into::into)
        .collect();
    let mut kernel = if args.quiet {
        Ok(BTreeSet::new())
    } else {
        load_kernel_syscalls()
    };
    for (i, set) in SYSCALL_FILTER_SETS.iter().enumerate() {
        if i > 0 {
            println!();
        }
        dump_syscall_filter(set);
        for syscall in members(set) {
            if let Ok(kernel) = &mut kernel {
                kernel.remove(syscall);
            }
            if set.name != KNOWN {
                known.remove(syscall);
            }
        }
    }

    if args.quiet {
        return Ok(0);
    }
    show_rest(
        "Ungrouped System Calls",
        "known but not included in any of the groups except @known",
        &known,
    );
    match kernel {
        Ok(kernel) => show_rest(
            "Unlisted System Calls",
            "supported by the local kernel, but not included in any of the groups listed above",
            &kernel,
        ),
        Err(e) => {
            println!();
            let _ = sd_basic::stdio::stdout().flush();
            log_notice_errno!(
                e,
                "# Not showing unlisted system calls, couldn't retrieve kernel system call list"
            );
        }
    }
    Ok(0)
}
