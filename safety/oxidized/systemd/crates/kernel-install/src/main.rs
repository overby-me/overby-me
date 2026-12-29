//! kernel-install, and as `installkernel` what the makefiles of the kernel call: `src/kernel-install/kernel-install.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    suggested: "libcrypto.so.4", "libcryptsetup.so.12";
}

mod context;

use std::ffi::OsString;
use std::os::fd::{AsFd, OwnedFd};
use std::process::ExitCode;

use nix::fcntl::OFlag;
use nix::mount::MntFlags;
use nix::sys::utsname::uname;
use sd_basic::ansi_color::ansi_highlight_green_red;
use sd_basic::chase::{ChaseFlags, chase_and_openat};
use sd_basic::fs_util::{access_nofollow, access_nofollow_at};
use sd_basic::image_policy::{ImagePolicy, parse_image_policy_argument};
use sd_basic::log::{LOG_DEBUG, log_set_max_level};
use sd_basic::mount_util::umount_recursive;
use sd_basic::path_util::path_join;
use sd_basic::recurse_dir::{RecurseDirFlags, readdir_all};
use sd_basic::string_util::delete_chars;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_error_errno_field, log_notice,
};
use sd_boot_shared::boot_entry::{BootEntryToken, parse_boot_entry_token_type};
use sd_boot_shared::bootspec::BootEntryType;
use sd_dissect::dissect_image::{DissectImageFlags, mount_image_privately_interactively};
use sd_shared::format_table::{Cell, CellData, Table, TableErsatz};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function_with_positive_failure};
use sd_shared::options::{
    ENTRY_TOKEN, HELP, INTROSPECT_CLI, JSON, MAKE_ENTRY_DIRECTORY, NO_LEGEND, NO_PAGER, Opt,
    VERSION, option, option_long,
};
use sd_shared::pager::PagerFlags;
use sd_shared::parse_argument::{parse_boolean_argument, parse_json_argument, parse_path_argument};
use sd_shared::verbs::{
    Cli, CommandDescription, CommandFlags, VERB_ANY, VerbFlags, command, invoked_as, should_bypass,
    verb, verb_noarg,
};
use sd_varlink::json::FormatFlags;

use context::{Action, Context};

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    NO_LEGEND,
    option("v", "verbose", "", "Increase verbosity"),
    option_long("esp-path", "PATH", "Path to the EFI System Partition (ESP)"),
    option_long("boot-path", "PATH", "Path to the $BOOT partition"),
    MAKE_ENTRY_DIRECTORY,
    ENTRY_TOKEN,
    option_long(
        "entry-type",
        "TYPE",
        "Operate only on the specified bootloader entry type (type1, type2, all)",
    ),
    NO_PAGER,
    JSON,
    option_long("root", "PATH", "Operate on an alternate filesystem root"),
    option_long("image", "PATH", "Operate on disk image as filesystem root"),
    option_long(
        "image-policy",
        "POLICY",
        "Specify disk image dissection policy",
    ),
    INTROSPECT_CLI,
];

const KERNEL_ARGSPEC: &[&str] = &["[[[KERNEL-VERSION] KERNEL-IMAGE] [INITRD ...]]"];

static CLI: Cli<Args> = Cli {
    items: &[
        command(CommandDescription {
            names: &["kernel-install"],
            abstract_: "Add and remove kernel and initrd images to and from the boot partition.",
            footer: "This program may also be invoked as 'installkernel':\n  \
                     installkernel [OPTION…] VERSION VMLINUZ [MAP] [INSTALLATION-DIR]\n\
                     (The optional arguments are passed by kernel build system, but ignored.)",
            man_pages: &["kernel-install(8)"],
            flags: CommandFlags::HELP_SEPARATE,
            ..CommandDescription::EMPTY
        }),
        verb(
            verb_add,
            "add",
            KERNEL_ARGSPEC,
            1,
            VERB_ANY,
            VerbFlags::empty(),
            "Add a kernel and initrd images to the boot partition",
        ),
        verb_noarg(
            verb_add_all,
            "add-all",
            "Add all kernels found in /usr/lib/modules/",
        ),
        verb(
            verb_remove,
            "remove",
            &["KERNEL-VERSION"],
            2,
            VERB_ANY,
            VerbFlags::empty(),
            "Remove a kernel from the boot partition",
        ),
        verb(
            verb_inspect,
            "inspect",
            KERNEL_ARGSPEC,
            1,
            VERB_ANY,
            VerbFlags::DEFAULT,
            "Print details about the installation",
        ),
        verb_noarg(verb_list, "list", "List installed kernels"),
        verb(
            verb_help,
            "help",
            &[],
            VERB_ANY,
            VERB_ANY,
            VerbFlags::empty(),
            "Show this help",
        ),
        command(CommandDescription {
            names: &["installkernel"],
            abstract_: "Add and remove kernel and initrd images to and from the boot partition.",
            argspec: &["VERSION VMLINUZ [MAP] [INSTALLATION-DIR]"],
            footer: "This is a compat interface intended only to be called from kernel Makefiles.",
            man_pages: &["kernel-install(8)"],
            ..CommandDescription::EMPTY
        }),
    ],
    options: OPTIONS,
};

pub struct Args {
    verbose: bool,
    esp_path: Option<String>,
    xbootldr_path: Option<String>,
    /// `None` is up to the layout.
    make_entry_directory: Option<bool>,
    pager_flags: PagerFlags,
    json_format_flags: FormatFlags,
    root: Option<String>,
    image: Option<String>,
    image_policy: Option<ImagePolicy>,
    legend: bool,
    entry_token: BootEntryToken,
    boot_entry_type: Option<BootEntryType>,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            verbose: false,
            esp_path: None,
            xbootldr_path: None,
            make_entry_directory: None,
            pager_flags: PagerFlags::empty(),
            json_format_flags: FormatFlags::OFF,
            root: None,
            image: None,
            image_policy: None,
            legend: true,
            entry_token: BootEntryToken::default(),
            boot_entry_type: None,
        }
    }
}

fn bypass() -> bool {
    should_bypass("KERNEL_INSTALL")
}

fn refuse_root(args: &Args, verb: &str) -> Result {
    if args.root.is_some() {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "'{verb}' does not support --root= or --image=."
        ));
    }
    Ok(())
}

fn running_kernel() -> Result<String> {
    Ok(uname()?.release().to_string_lossy().into_owned())
}

fn kernel_from_version(version: &str) -> Result<String> {
    let vmlinuz = path_join(&["/usr/lib/modules/", version, "/vmlinuz"]);
    match access_nofollow(&vmlinuz, libc::F_OK) {
        Err(Errno::ENOENT) => Err(log_error_errno_field!(
            Errno::ENOENT,
            "Kernel image not installed to '{vmlinuz}', specify kernel kernel image path explicitly."
        )),
        Err(e) => Err(log_error_errno!(
            e,
            "Failed to determine if kernel image is installed to '{vmlinuz}'"
        )),
        Ok(()) => Ok(vmlinuz),
    }
}

fn do_add(
    c: &mut Context,
    version: Option<&str>,
    kernel: Option<&str>,
    initrds: &[String],
) -> Result<i32> {
    let version = match version {
        Some(version) => version.to_owned(),
        None => running_kernel()?,
    };
    let kernel = match kernel {
        Some(kernel) => kernel.to_owned(),
        None => kernel_from_version(&version)?,
    };
    c.set_version(Some(&version))?;
    c.set_kernel(Some(&kernel))?;
    c.set_initrds(initrds)?;
    c.prepare_execution()?;
    c.execute()
}

/// Version, image and initrds of a kernel. A single argument is the image, not the version, although that would be the
/// first one. Whatever is empty or "-" was left out.
fn kernel_arguments(argv: &[String]) -> (Option<&str>, Option<&str>, &[String]) {
    let get = |i: usize| {
        argv.get(i)
            .map(String::as_str)
            .filter(|s| !s.is_empty() && *s != "-")
    };
    let initrds = argv.get(3..).unwrap_or_default();
    if argv.len() > 2 {
        (get(1), get(2), initrds)
    } else {
        (None, get(1), initrds)
    }
}

fn verb_add(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    refuse_root(args, "add")?;
    if bypass() {
        return Ok(0);
    }
    let mut c = Context::from_cmdline(args, Action::Add)?;
    let (version, kernel, initrds) = kernel_arguments(argv);
    do_add(&mut c, version, kernel, initrds)
}

/// The directory with a directory per version, and the names of these.
fn open_modules(c: &Context, args: &Args) -> Result<(OwnedFd, Vec<String>)> {
    let root = args.root.as_deref().unwrap_or_default();
    let flags = OFlag::O_DIRECTORY | OFlag::O_RDONLY | OFlag::O_CLOEXEC;
    let modules = "/usr/lib/modules";
    let fd = chase_and_openat(c.rfd(), c.rfd(), modules, ChaseFlags::empty(), flags)
        .map_err(|e| log_error_errno!(e, "Failed to open {root}/usr/lib/modules/"))?;
    let flags =
        RecurseDirFlags::SORT | RecurseDirFlags::IGNORE_DOT | RecurseDirFlags::MUST_BE_DIRECTORY;
    let names = readdir_all(fd.as_fd(), flags)
        .map_err(|e| log_error_errno!(e, "Failed to numerate /usr/lib/modules/ contents"))?
        .iter()
        .filter_map(|d| d.name().map(str::to_owned))
        .collect();
    Ok((fd, names))
}

fn has_kernel(fd: &OwnedFd, args: &Args, version: &str) -> bool {
    let vmlinuz = path_join(&[version, "vmlinuz"]);
    match access_nofollow_at(fd.as_fd(), &vmlinuz, libc::F_OK) {
        Ok(()) => true,
        Err(e) => {
            if e != Errno::ENOENT {
                let root = args.root.as_deref().unwrap_or_default();
                log_debug_errno!(
                    e,
                    "Failed to check if '{root}/usr/lib/modules/{vmlinuz}' exists, ignoring"
                );
            }
            false
        }
    }
}

fn verb_add_all(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    refuse_root(args, "add-all")?;
    if bypass() {
        return Ok(0);
    }
    let c = Context::from_cmdline(args, Action::Add)?;
    let (fd, versions) = open_modules(&c, args)?;
    let mut n = 0;
    let mut ret = Ok(0);
    for version in &versions {
        if !has_kernel(&fd, args, version) {
            log_notice!("Not adding version '{version}', because kernel image not found.");
            continue;
        }
        // It is looked up below the root directory anyway.
        let full = path_join(&["/usr/lib/modules/", version, "vmlinuz"]);
        match do_add(&mut c.copy(), Some(version), Some(&full), &[]) {
            Ok(0) => n += 1,
            r if ret == Ok(0) => ret = r,
            _ => {}
        }
    }
    if n > 0 {
        log_debug!("Installed {n} kernel(s).");
    } else if ret == Ok(0) {
        ret = Err(log_error_synthetic!(
            Errno::ENOENT,
            "No kernels to install found."
        ));
    }
    ret
}

/// `installkernel VERSION VMLINUZ MAP INSTALLATION-DIR`, of which the last two are ignored.
fn run_as_installkernel(argv: &[String], args: &mut Args) -> Result<i32> {
    let [version, vmlinuz, ..] = argv else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "'installkernel' command requires at least two arguments."
        ));
    };
    verb_add(
        &["add".to_owned(), version.clone(), vmlinuz.clone()],
        0,
        args,
    )
}

fn verb_remove(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    refuse_root(args, "remove")?;
    if argv.len() > 2 {
        log_debug!(
            "Too many arguments specified. 'kernel-install remove' takes only kernel version. \
             Ignoring residual arguments."
        );
    }
    if bypass() {
        return Ok(0);
    }
    let mut c = Context::from_cmdline(args, Action::Remove)?;
    // Unlike for "add" the running kernel is no default, it is too easy to remove that by mistake.
    c.set_version(argv.get(1).map(String::as_str))?;
    c.prepare_execution()?;
    c.execute()
}

fn verb_inspect(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let mut c = Context::from_cmdline(args, Action::Inspect)?;
    let (version, kernel, initrds) = kernel_arguments(argv);
    let mut version = version.map(str::to_owned);
    if version.is_none() && args.root.is_none() {
        version = Some(running_kernel()?);
    }
    let mut kernel = kernel.map(str::to_owned);
    if kernel.is_none()
        && let Some(version) = &version
    {
        kernel = Some(kernel_from_version(version)?);
    }
    c.set_version(version.as_deref())?;
    c.set_kernel(kernel.as_deref())?;
    c.set_initrds(initrds)?;
    c.prepare_execution()?;

    let mut t = Table::new_vertical();
    let string = |s: Option<&str>| s.map_or(CellData::Empty, |s| CellData::String(s.into()));
    // A list that was not set is no empty list.
    let strv = |l: &Vec<String>| match l.as_slice() {
        [] => CellData::Empty,
        l => CellData::Strv(l.to_vec()),
    };
    let version = c.version.clone().map_or(CellData::Empty, CellData::Version);
    for (field, data) in [
        ("Machine ID", CellData::Id128(c.machine_id)),
        (
            "Kernel Image Type",
            string(Some(c.kernel_image_type.as_str())),
        ),
        ("Layout", string(Some(c.layout_name()))),
        ("Boot Root", string(c.boot_root.as_deref())),
        (
            "Entry Token Type",
            string(Some(c.entry_token.kind.as_str())),
        ),
        ("Entry Token", string(c.entry_token.token.as_deref())),
        ("Entry Name Format", string(Some(c.entry_name_format()))),
        ("Entry Name", string(c.entry_name.as_deref())),
        ("Entry Directory", string(c.entry_dir.as_deref())),
        ("Kernel Version", version),
        ("Kernel", string(c.kernel.as_deref())),
        ("Initrds", strv(&c.initrds)),
        ("Initrd Generator", string(c.initrd_generator.as_deref())),
        ("UKI Generator", string(c.uki_generator.as_deref())),
        ("Plugins", strv(&c.plugins)),
        ("Plugin Environment", strv(&c.envp)),
    ] {
        t.set_json_field_name(t.rows() - 1, &delete_chars(field, " "));
        t.add(Cell::field(field));
        t.add(Cell::new(data));
    }
    if args.json_format_flags.contains(FormatFlags::OFF) {
        t.add(Cell::field("Plugin Arguments"));
        t.add(Cell::strv(c.argv.iter().skip(1).cloned()));
    }
    t.set_ersatz_string(TableErsatz::Unset);
    t.print_with_pager(args.json_format_flags, args.pager_flags, false)?;
    Ok(0)
}

fn verb_list(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let c = Context::from_cmdline(args, Action::Inspect)?;
    let (fd, versions) = open_modules(&c, args)?;
    let mut table = Table::new(&["version", "has kernel", "path"]);
    table.set_ersatz_string(TableErsatz::Dash);
    table.set_align_percent(1, 100);
    table.set_sort(&[0]);
    for version in versions {
        let exists = has_kernel(&fd, args, &version);
        let path = path_join(&["/usr/lib/modules/", &version]);
        table.add(Cell::new(CellData::Version(version)));
        table.add(
            Cell::new(CellData::BooleanCheckmark(exists)).color(ansi_highlight_green_red(exists)),
        );
        table.add(Cell::path(path));
    }
    table.print_with_pager(args.json_format_flags, args.pager_flags, args.legend)?;
    Ok(0)
}

fn verb_help(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    CLI.command_print_help_name("kernel-install", Some(args.pager_flags))
}

/// The arguments that are left, `None` if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>, args: &mut Args) -> Result<Option<Vec<String>>> {
    let mut opts = CLI.option_parser(argv);
    while let Some(option) = opts.option_parse()? {
        let arg = opts.optional_arg().unwrap_or_default();
        match option {
            "no-legend" => args.legend = false,
            "verbose" => {
                log_set_max_level(LOG_DEBUG);
                args.verbose = true;
            }
            "esp-path" => args.esp_path = parse_path_argument(arg, false)?,
            "boot-path" => args.xbootldr_path = parse_path_argument(arg, false)?,
            "make-entry-directory" => {
                args.make_entry_directory = match arg {
                    "auto" => None,
                    arg => Some(parse_boolean_argument(
                        "--make-entry-directory=",
                        Some(arg),
                    )?),
                };
            }
            "entry-token" => args.entry_token = parse_boot_entry_token_type(arg)?,
            "entry-type" => {
                args.boot_entry_type = if arg.is_empty() || arg == "all" {
                    None
                } else {
                    Some(BootEntryType::from_string(arg).ok_or_else(|| {
                        log_error_errno_field!(Errno::EINVAL, "Invalid entry type: {arg}")
                    })?)
                };
            }
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "json" => match parse_json_argument(arg)? {
                Some(flags) => args.json_format_flags = flags,
                None => return Ok(None),
            },
            "root" => args.root = parse_path_argument(arg, false)?,
            "image" => args.image = parse_path_argument(arg, false)?,
            "image-policy" => args.image_policy = Some(parse_image_policy_argument(arg)?),
            "help" => {
                CLI.command_print_help_name("kernel-install", Some(args.pager_flags))?;
                return Ok(None);
            }
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            _ => {
                CLI.introspect_cli(args.json_format_flags)?;
                return Ok(None);
            }
        }
    }
    if args.image.is_some() && args.root.is_some() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Please specify either --root= or --image=, the combination of both is not supported."
        ));
    }
    Ok(Some(opts.args()))
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let mut args = Args::default();
    let Some(rest) = parse_argv(argv, &mut args)? else {
        return Ok(0);
    };

    // The device has to stay as long as the image is mounted.
    let mut image = None;
    if let Some(path) = &args.image {
        use DissectImageFlags as F;
        let flags = F::GENERIC_ROOT
            | F::REQUIRE_ROOT
            | F::RELAX_VAR_CHECK
            | F::VALIDATE_OS
            | F::ALLOW_USERSPACE_VERITY;
        let (mounted_dir, _, loop_device) =
            mount_image_privately_interactively(path, args.image_policy.as_ref(), flags)?;
        args.root = Some(mounted_dir.clone());
        image = Some((mounted_dir, loop_device));
    }

    let r = if invoked_as().contains("installkernel") {
        run_as_installkernel(&rest, &mut args)
    } else {
        CLI.dispatch_verb(&rest, &mut args)
    };
    if let Some((mounted_dir, _)) = &image {
        let _ = umount_recursive(mounted_dir, MntFlags::empty());
    }
    r
}

fn main() -> ExitCode {
    main_function_with_positive_failure(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments() {
        let split = |s: &str| s.split(' ').map(str::to_owned).collect::<Vec<_>>();
        let check = |argv: &str, version, kernel, n| {
            let argv = split(argv);
            let (v, k, initrds) = kernel_arguments(&argv);
            assert_eq!((v, k, initrds.len()), (version, kernel, n), "{argv:?}");
        };
        check("add", None, None, 0);
        check("add /k", None, Some("/k"), 0);
        check("add 1 /k", Some("1"), Some("/k"), 0);
        check("add 1 -", Some("1"), None, 0);
        check("add - /k a b", None, Some("/k"), 2);
        check("add -", None, None, 0);
    }
}
