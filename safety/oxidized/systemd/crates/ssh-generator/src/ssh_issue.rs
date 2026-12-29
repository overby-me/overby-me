//! systemd-ssh-issue: `src/ssh-generator/ssh-issue.c`

sd_basic::link_shared_library!();

mod ssh_util;

#[macro_use(print)]
extern crate sd_basic;

use std::ffi::OsString;
use std::fs::{File, Permissions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::process::ExitCode;

use nix::fcntl::OFlag;
use sd_basic::errno::errno_of;
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::mkdir::mkdir_parents;
use sd_basic::socket_util::vsock_cid_is_regular;
use sd_basic::string_util::empty_or_dash;
use sd_basic::tmpfile_util::{
    LinkTmpfileFlags, TmpfileCleanup, flink_tmpfile_at, open_tmpfile_linkable,
};
use sd_basic::virt::detect_virtualization;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno_field, log_error_errno, log_notice, log_warning,
};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option_long};
use sd_shared::parse_argument::parse_path_argument;
use sd_shared::verbs::{Cli, CommandDescription, Item, command, verb_noarg};
use sd_varlink::json::FormatFlags;

use ssh_util::{vsock_get_local_cid_or_warn, vsock_open_or_warn};

struct Context {
    /// None for standard output.
    issue_path: Option<String>,
}

const ITEMS: &[Item<Context>] = &[
    command(CommandDescription {
        names: &["systemd-ssh-issue"],
        abstract_: "Create or remove the /run/issue.d/ file announcing the SSH VSOCK address.",
        man_pages: &["systemd-ssh-issue(1)"],
        ..CommandDescription::EMPTY
    }),
    verb_noarg(verb_make_vsock, "make-vsock", "Generate the issue file"),
    verb_noarg(verb_rm_vsock, "rm-vsock", "Remove the issue file"),
];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option_long("make-vsock", "", ""),
    option_long("rm-vsock", "", ""),
    option_long(
        "issue-path",
        "PATH",
        "Change path to /run/issue.d/50-ssh-vsock.issue",
    ),
    INTROSPECT_CLI,
];

static CLI: Cli<Context> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// None if this is no VM that can be reached with `AF_VSOCK`.
fn acquire_cid() -> Result<Option<u32>> {
    let v = detect_virtualization()
        .map_err(|e| log_error_errno!(e, "Failed to detect if we run in a VM"))?;
    // A container inside of a VM is not reachable this way.
    if !v.is_vm() {
        log_debug!("Not running in a VM, not creating issue file.");
        return Ok(None);
    }
    if vsock_open_or_warn()?.is_none() {
        return Ok(None);
    }
    vsock_get_local_cid_or_warn()
}

fn write_issue_file(path: &str, text: &str) -> Result {
    mkdir_parents(path, 0o755)
        .map_err(|e| log_error_errno!(e, "Failed to create parent directories of '{path}'"))?;
    let (fd, t) = open_tmpfile_linkable(path, OFlag::O_WRONLY | OFlag::O_CLOEXEC)
        .map_err(|e| log_error_errno!(e, "Failed to create '{path}'"))?;
    let mut t = TmpfileCleanup::new(AT_FDCWD, t);
    let mut f = File::from(fd);
    f.set_permissions(Permissions::from_mode(0o644))
        .map_err(|e| log_error_errno!(e, "Failed to adjust access mode of '{path}'"))?;
    f.write_all(text.as_bytes())
        .map_err(|e| errno_of(&e))
        .and_then(|()| {
            flink_tmpfile_at(&mut f, AT_FDCWD, t.path(), path, LinkTmpfileFlags::REPLACE)
        })
        .map_err(|e| log_error_errno!(e, "Failed to move '{path}' into place"))?;
    t.disarm();
    Ok(())
}

fn verb_make_vsock(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let Some(cid) = acquire_cid()? else {
        log_debug!("Not running in a VSOCK enabled VM, skipping.");
        return Ok(0);
    };

    // VMADDR_CID_ANY is no valid destination, even if the hardware database says that it works for this VM.
    let text = if vsock_cid_is_regular(cid) {
        format!("Try contacting this VM's SSH server via 'ssh vsock%{cid}' from host.\n\n")
    } else {
        "This VM's SSH server is available over AF_VSOCK.\n\n".to_owned()
    };
    match &c.issue_path {
        Some(path) => write_issue_file(path, &text)?,
        None => print!("{text}"),
    }
    Ok(0)
}

fn verb_rm_vsock(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let Some(path) = &c.issue_path else {
        log_notice!("STDOUT selected for issue file, not removing.");
        return Ok(0);
    };
    match nix::unistd::unlink(path.as_str()) {
        Ok(()) => log_debug!("Successfully removed '{path}'."),
        Err(Errno::ENOENT) => {
            log_debug_errno_field!(
                Errno::ENOENT,
                "File '{path}' does not exist, no operation executed."
            );
        }
        Err(e) => return Err(log_error_errno!(e, "Failed to remove '{path}'")),
    }
    Ok(0)
}

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<(Context, Vec<String>)>> {
    let mut c = Context {
        issue_path: Some("/run/issue.d/50-ssh-vsock.issue".into()),
    };
    let mut verb = None;

    let mut opts = CLI.option_parser(argv);
    while let Some(o) = opts.option_parse()? {
        match o {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "make-vsock" | "rm-vsock" => verb = Some(o),
            "issue-path" => {
                c.issue_path = if empty_or_dash(opts.arg()) {
                    None
                } else {
                    parse_path_argument(opts.arg(), false)?
                };
            }
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }

    let args = opts.args();
    let Some(verb) = verb else {
        return Ok(Some((c, args.clone())));
    };
    if !args.is_empty() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Invalid use of compat option --make-vsock/--rm-vsock."
        ));
    }
    log_warning!(
        "Options --make-vsock/--rm-vsock have been replaced by make-vsock/rm-vsock verbs."
    );
    Ok(Some((c, vec![verb.into()])))
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let Some((mut c, args)) = parse_argv(argv)? else {
        return Ok(0);
    };
    CLI.dispatch_verb(&args, &mut c)
}

fn main() -> ExitCode {
    main_function(run)
}
