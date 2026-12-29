//! systemd-firstboot: `src/firstboot/firstboot.c`

#[macro_use(print, println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libcrypt.so.2", "libselinux.so.1";
    suggested: "libcrypto.so.4", "libcryptsetup.so.12", "libpwquality.so.1";
}

mod root_account;

use sd_basic::stdio::stdout;
use std::ffi::OsString;
use std::io::{BufReader, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::process::ExitCode;
use std::rc::Rc;

use nix::fcntl::{OFlag, open, openat};
use nix::sys::stat::{Mode, umask};
use nix::unistd::{UnlinkatFlags, unlinkat};
use sd_basic::ansi_color::{ANSI_HIGHLIGHT, ANSI_NORMAL, ansi_grey, ansi_normal, colors_enabled};
use sd_basic::chase::{ChaseFlags, chase_and_open_parent_at};
use sd_basic::config::ZONEINFO_DIR;
use sd_basic::copy::{CopyFlags, copy_file_atomic_at};
use sd_basic::creds_util::read_credential_string;
use sd_basic::env_file::{WriteEnvFileFlags, write_env_file_label, write_vconsole_conf};
use sd_basic::fd_util::{AT_FDCWD, stdio_fds};
use sd_basic::fileio::{WriteStringFileFlags, read_one_line_file, write_string_file_full_label};
use sd_basic::firstboot_util::{FirstBootMode, firstboot_mode_from_cmdline};
use sd_basic::fs_util::{
    SymlinkFlags, access_nofollow_at, readlink_malloc, symlinkat_atomic_full_label,
};
use sd_basic::glyph_util::{Glyph, emoji_enabled, glyph};
use sd_basic::hostname_setup::hostname_substitute_wildcards;
use sd_basic::hostname_util::{
    HOSTNAME_WILDCARDS, ValidHostnameFlags, etc_hostname, hostname_cleanup, hostname_is_valid,
    machine_tags_from_string,
};
use sd_basic::id128::{Id128, sd_id128_from_string, sd_id128_randomize};
use sd_basic::image_policy::{ImagePolicy, parse_image_policy_argument};
use sd_basic::kbd_util::{get_keymaps, keymap_exists, keymap_is_valid};
use sd_basic::label_util::{mac_init, mac_label_context_new};
use sd_basic::locale_setup::{
    LocaleLangFromEfiFlags, SYSTEMD_DEFAULT_LOCALE, etc_locale_conf, etc_vconsole_conf,
    locale_lang_from_efi,
};
use sd_basic::locale_util::{get_locales, locale_is_installed, locale_is_valid};
use sd_basic::log::{LOG_DEBUG, LogPrefix};
use sd_basic::os_util::{
    os_release_pretty_name, parse_os_release_at, unescape_fancy_name, use_fancy_name,
};
use sd_basic::path_util::{empty_to_root, path_make_relative_parent};
use sd_basic::plymouth_util::plymouth_hide_splash;
use sd_basic::prompt_util::{Prompt, PromptFlags, chrome_hide, chrome_show, prompt_loop};
use sd_basic::selinux_util::LabelContext;
use sd_basic::stat_util::dir_fd_is_root;
use sd_basic::terminal_util::{
    TerminalResetFlags, getttyname_harder, terminal_reset_defensive_locked, tty_is_vc_resolve,
};
use sd_basic::time::{etc_localtime, get_timezones, timezone_is_valid, verify_timezone};
use sd_basic::user_util::{
    PASSWORD_SEE_SHADOW, PASSWORD_UNPROVISIONED, fgetpwent_sane, fgetspent_sane,
};
use sd_basic::vconsole_util::{
    VCContext, vconsole_convert_to_x11, vconsole_keymap_from_efi, vconsole_serialize,
};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_error_errno_field,
    log_full_errno_field, log_info, log_warning, log_warning_errno, log_warning_errno_field,
};
use sd_bus::Bus;
use sd_bus::RuntimeScope;
use sd_bus::bus_util::{BusTransport, bus_connect_transport_systemd, bus_log_connect_error};
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method};
use sd_bus_shared::bus_unit_util::bus_service_manager_reload;
use sd_bus_shared::bus_wait_for_jobs::{
    WaitJobsFlags, bus_wait_for_jobs_new, bus_wait_for_jobs_one,
};
use sd_dissect::dissect_image::{DissectImageFlags, mount_image_privately_interactively};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option_long};
use sd_shared::parse_argument::{parse_boolean_argument, parse_path_argument};
use sd_shared::pretty_print::terminal_urlify;
use sd_shared::prompt_util::mute_console;
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::{Builder, FormatFlags};
use sd_varlink::{Varlink, error_to_errno};

/// How new files replace what is there.
const REPLACE_FILE: WriteStringFileFlags = WriteStringFileFlags::CREATE
    .union(WriteStringFileFlags::SYNC)
    .union(WriteStringFileFlags::ATOMIC)
    .union(WriteStringFileFlags::LABEL);

#[derive(Default)]
struct Args {
    root: Option<String>,
    image: Option<String>,
    image_policy: Option<ImagePolicy>,
    locale: Option<String>,
    locale_messages: Option<String>,
    keymap: Option<String>,
    timezone: Option<String>,
    hostname: Option<String>,
    machine_id: Option<Id128>,
    machine_tags: Option<Vec<String>>,
    root_password: Option<String>,
    root_password_is_hashed: bool,
    root_shell: Option<String>,
    kernel_cmdline: Option<String>,
    prompt_locale: bool,
    prompt_keymap: bool,
    prompt_keymap_auto: bool,
    prompt_timezone: bool,
    prompt_hostname: bool,
    prompt_root_password: bool,
    prompt_root_shell: bool,
    headless: bool,
    copy_locale: bool,
    copy_keymap: bool,
    copy_timezone: bool,
    copy_root_password: bool,
    copy_root_shell: bool,
    force: bool,
    delete_root_password: bool,
    no_welcome: bool,
    no_chrome: bool,
    mute_console: bool,
    reset: bool,
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-firstboot"],
    abstract_: "Configure basic settings of the system.",
    man_pages: &["systemd-firstboot(1)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option_long("root", "PATH", "Operate on an alternate filesystem root"),
    option_long("image", "PATH", "Operate on disk image as filesystem root"),
    option_long(
        "image-policy",
        "POLICY",
        "Specify disk image dissection policy",
    ),
    option_long("locale", "LOCALE", "Set primary locale (LANG=)"),
    option_long(
        "locale-messages",
        "LOCALE",
        "Set message locale (LC_MESSAGES=)",
    ),
    option_long("keymap", "KEYMAP", "Set keymap"),
    option_long("timezone", "TIMEZONE", "Set timezone"),
    option_long("hostname", "NAME", "Set hostname"),
    option_long("setup-machine-id", "", "Set a random machine ID"),
    option_long("machine-id", "ID", "Set specified machine ID"),
    option_long("machine-tags", "TAG[:…]", "Set machine tags"),
    option_long(
        "root-password",
        "PASSWORD",
        "Set root password from plaintext password",
    ),
    option_long("root-password-file", "FILE", "Set root password from file"),
    option_long(
        "root-password-hashed",
        "HASH",
        "Set root password from hashed password",
    ),
    option_long("root-shell", "SHELL", "Set root shell"),
    option_long("kernel-command-line", "CMDLINE", "Set kernel command line"),
    option_long("prompt-locale", "", "Prompt the user for locale settings"),
    option_long("prompt-keymap", "", "Prompt the user for keymap settings"),
    option_long(
        "prompt-keymap-auto",
        "",
        "Prompt the user for keymap settings if invoked on local console",
    ),
    option_long("prompt-timezone", "", "Prompt the user for timezone"),
    option_long("prompt-hostname", "", "Prompt the user for hostname"),
    option_long(
        "prompt-root-password",
        "",
        "Prompt the user for root password",
    ),
    option_long("prompt-root-shell", "", "Prompt the user for root shell"),
    option_long("prompt", "", "Prompt for all of the above"),
    option_long("copy-locale", "", "Copy locale from host"),
    option_long("copy-keymap", "", "Copy keymap from host"),
    option_long("copy-timezone", "", "Copy timezone from host"),
    option_long("copy-root-password", "", "Copy root password from host"),
    option_long("copy-root-shell", "", "Copy root shell from host"),
    option_long("copy", "", "Copy all of the above"),
    option_long("force", "", "Overwrite existing files"),
    option_long("delete-root-password", "", "Delete root password"),
    option_long("welcome", "BOOL", "Whether to show the welcome text"),
    option_long(
        "chrome",
        "BOOL",
        "Whether to show a color bar at top and bottom of terminal",
    ),
    option_long(
        "mute-console",
        "BOOL",
        "Whether to disallow kernel/PID 1 writes to the console while running",
    ),
    option_long("reset", "", "Remove existing files"),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut a = Args::default();
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        // Most options are just stored.
        let value = || Some(opts.arg().to_owned());
        match c {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "root" => a.root = parse_path_argument(opts.arg(), true)?,
            "image" => a.image = parse_path_argument(opts.arg(), false)?,
            "image-policy" => a.image_policy = Some(parse_image_policy_argument(opts.arg())?),
            "locale" => a.locale = value(),
            "locale-messages" => a.locale_messages = value(),
            "keymap" => {
                if !keymap_is_valid(opts.arg()) {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Keymap {} is not valid.",
                        opts.arg()
                    ));
                }
                a.keymap = value();
            }
            "timezone" => {
                if verify_timezone(opts.arg(), libc::LOG_ERR).is_err() {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Timezone {} is not valid.",
                        opts.arg()
                    ));
                }
                a.timezone = value();
            }
            "hostname" => {
                let name = opts.arg();
                if !hostname_is_valid(name, ValidHostnameFlags::TRAILING_DOT | HOSTNAME_WILDCARDS) {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Host name {name} is not valid."
                    ));
                }
                a.hostname = Some(hostname_cleanup(name));
            }
            "setup-machine-id" => a.machine_id = Some(sd_id128_randomize()),
            "machine-id" => {
                a.machine_id = Some(sd_id128_from_string(opts.arg()).map_err(|e| {
                    log_error_errno_field!(e, "Failed to parse machine id {}.", opts.arg())
                })?)
                .filter(|id| !id.is_null());
            }
            "machine-tags" => {
                a.machine_tags =
                    Some(machine_tags_from_string(opts.arg(), false).map_err(|e| {
                        log_error_errno!(e, "Failed to parse machine tags '{}'", opts.arg())
                    })?)
                    .filter(|l| !l.is_empty());
            }
            "root-password" => (a.root_password, a.root_password_is_hashed) = (value(), false),
            "root-password-file" => {
                let password = read_one_line_file(opts.arg())
                    .map_err(|e| log_error_errno!(e, "Failed to read {}", opts.arg()))?;
                (a.root_password, a.root_password_is_hashed) = (Some(password), false);
            }
            "root-password-hashed" => {
                (a.root_password, a.root_password_is_hashed) = (value(), true)
            }
            "root-shell" => a.root_shell = value(),
            "kernel-command-line" => a.kernel_cmdline = value(),
            "prompt-locale" => a.prompt_locale = true,
            "prompt-keymap" => (a.prompt_keymap, a.prompt_keymap_auto) = (true, false),
            "prompt-keymap-auto" => a.prompt_keymap_auto = true,
            "prompt-timezone" => a.prompt_timezone = true,
            "prompt-hostname" => a.prompt_hostname = true,
            "prompt-root-password" => a.prompt_root_password = true,
            "prompt-root-shell" => a.prompt_root_shell = true,
            "prompt" => a.set_prompts(true),
            "copy-locale" => a.copy_locale = true,
            "copy-keymap" => a.copy_keymap = true,
            "copy-timezone" => a.copy_timezone = true,
            "copy-root-password" => a.copy_root_password = true,
            "copy-root-shell" => a.copy_root_shell = true,
            "copy" => {
                a.copy_locale = true;
                a.copy_keymap = true;
                a.copy_timezone = true;
                a.copy_root_password = true;
                a.copy_root_shell = true;
            }
            "force" => a.force = true,
            "delete-root-password" => a.delete_root_password = true,
            "welcome" => a.no_welcome = !parse_boolean_argument("--welcome=", Some(opts.arg()))?,
            "chrome" => a.no_chrome = !parse_boolean_argument("--chrome=", Some(opts.arg()))?,
            "mute-console" => {
                a.mute_console = parse_boolean_argument("--mute-console=", Some(opts.arg()))?;
            }
            "reset" => a.reset = true,
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }

    if a.delete_root_password
        && (a.copy_root_password || a.root_password.is_some() || a.prompt_root_password)
    {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--delete-root-password cannot be combined with other root password options."
        ));
    }
    if a.image.is_some() && a.root.is_some() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--root= and --image= cannot be used together."
        ));
    }
    if a.machine_id.is_some() && a.image.is_none() && a.root.is_none() && !a.force {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--machine-id=/--setup-machine-id only works with --root= or --image=."
        ));
    }
    Ok(Some(a))
}

impl Args {
    fn set_prompts(&mut self, b: bool) {
        self.prompt_locale = b;
        self.prompt_keymap = b;
        self.prompt_keymap_auto = false;
        self.prompt_timezone = b;
        self.prompt_hostname = b;
        self.prompt_root_password = b;
        self.prompt_root_shell = b;
    }
}

/// The value unless it is empty.
fn non_empty(s: &Option<String>) -> Option<&str> {
    s.as_deref().filter(|s| !s.is_empty())
}

fn read_credential_or_debug(name: &str) -> Option<String> {
    read_credential_string(name)
        .inspect_err(|e| {
            log_debug_errno!(*e, "Failed to read credential {name}, ignoring");
        })
        .ok()
}

/// Whether to do something about the file, i.e. it is missing, or `--force` was given.
fn should_configure(args: &Args, dir_fd: BorrowedFd, filename: &str) -> Result<bool> {
    let open_file = |name: &str| {
        let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
        openat(dir_fd, name, flags, Mode::empty()).map(|fd| BufReader::new(std::fs::File::from(fd)))
    };
    let cannot_access = |e: Errno| log_error_errno!(e, "Failed to access {filename}");

    if filename != "passwd" || args.force {
        return match access_nofollow_at(dir_fd, filename, libc::F_OK) {
            Ok(()) => Ok(args.force),
            Err(Errno::ENOENT) => Ok(true),
            Err(e) => Err(cannot_access(e)),
        };
    }

    // The root account may exist without having been configured.
    let mut passwd = match open_file(filename) {
        Ok(f) => f,
        Err(Errno::ENOENT) => return Ok(true),
        Err(e) => return Err(cannot_access(e)),
    };
    loop {
        match fgetpwent_sane(&mut passwd) {
            Ok(Some(i)) if i.name != "root" => {}
            Ok(Some(i)) if i.passwd == PASSWORD_SEE_SHADOW => break,
            Ok(Some(_)) => {
                log_debug!(
                    "passwd: root account with non-shadow password found, treating root as configured"
                );
                return Ok(false);
            }
            Ok(None) => {
                log_debug!("No root account found in {filename}, assuming root is not configured.");
                return Ok(true);
            }
            Err(e) => return Err(log_error_errno!(e, "Failed to read {filename}")),
        }
    }

    let mut shadow = match open_file("shadow") {
        Ok(f) => f,
        Err(Errno::ENOENT) => {
            log_debug!("No shadow file found, assuming root is not configured.");
            return Ok(true);
        }
        Err(e) => return Err(log_error_errno!(e, "Failed to access shadow")),
    };
    loop {
        match fgetspent_sane(&mut shadow) {
            Ok(Some(j)) if j.name != "root" => {}
            Ok(Some(j)) => {
                let unprovisioned = j.passwd == PASSWORD_UNPROVISIONED;
                log_debug!(
                    "Root account found, {}.",
                    if unprovisioned {
                        "with unprovisioned password, treating root as not configured"
                    } else {
                        "treating root as configured"
                    }
                );
                return Ok(unprovisioned);
            }
            Ok(None) => {
                log_debug!("No root account found in shadow, assuming root is not configured.");
                return Ok(true);
            }
            Err(e) => return Err(log_error_errno!(e, "Failed to read shadow")),
        }
    }
}

fn is_host_root(rfd: BorrowedFd) -> bool {
    dir_fd_is_root(rfd).unwrap_or_else(|e| {
        log_debug_errno!(
            e,
            "Unable to determine if operating on host root directory, assuming we are"
        );
        true
    })
}

fn locale_is_ok(rfd: BorrowedFd, name: &str) -> bool {
    if is_host_root(rfd) {
        locale_is_installed(name) == Ok(true)
    } else {
        locale_is_valid(name)
    }
}

fn keymap_is_ok(rfd: BorrowedFd, name: &str) -> bool {
    if is_host_root(rfd) {
        keymap_exists(name) == Ok(true)
    } else {
        keymap_is_valid(name)
    }
}

struct FirstBoot {
    args: Args,
    rfd: OwnedFd,
    /// For the labels of files below `--root=`.
    label_context: Option<Rc<LabelContext>>,
    welcome_done: bool,
    mute_console_link: Option<Varlink>,
    bus: Option<Bus>,
}

impl FirstBoot {
    /// Call this before asking anything.
    fn print_welcome(&mut self) {
        // Muting the console first would garble the screen.
        if !self.args.no_welcome {
            let _ = plymouth_hide_splash();
        }
        if self.mute_console_link.is_none() && self.args.mute_console {
            self.mute_console_link = mute_console().ok();
        }
        if self.args.no_welcome {
            return;
        }
        if self.welcome_done {
            println!();
            return;
        }

        let _ = terminal_reset_defensive_locked(stdio_fds()[1], TerminalResetFlags::empty());
        if !self.args.no_chrome {
            chrome_show("Initial Setup", None, terminal_urlify);
        }

        let keys = ["PRETTY_NAME", "FANCY_NAME", "NAME", "ANSI_COLOR"];
        let [pretty_name, fancy_name, os_name, ansi_color] =
            parse_os_release_at(self.rfd.as_fd(), keys).unwrap_or_else(|e| {
                if e == Errno::ENOENT {
                    log_debug_errno!(e, "Failed to read os-release file, ignoring");
                } else {
                    log_warning_errno!(e, "Failed to read os-release file, ignoring");
                }
                Default::default()
            });
        let pn = os_release_pretty_name(pretty_name.as_deref(), os_name.as_deref());
        let ac = non_empty(&ansi_color).unwrap_or("0");
        let fancy_name = fancy_name.and_then(|name| unescape_fancy_name(&name));
        let name = match &fancy_name {
            Some(name) if use_fancy_name(Some(name)) => Some(name.clone()),
            _ if colors_enabled() => Some(format!("\x1b[{ac}m{pn}")),
            _ => None,
        };
        match name {
            Some(name) => println!(
                "{ANSI_HIGHLIGHT}Welcome to {ANSI_NORMAL}{name}{ANSI_HIGHLIGHT}!{ANSI_NORMAL}"
            ),
            None => println!("Welcome to {pn}!"),
        }
        println!();
        if emoji_enabled() {
            print!("{} ", glyph(Glyph::Sparkles));
        }
        println!("Please configure the system!\n");
        self.welcome_done = true;
    }

    /// Whether to ask for something, given that it was requested.
    fn may_prompt_for(&self, what: &str, requested: bool) -> bool {
        if !requested {
            log_debug!("Prompting for {what} was not requested.");
            return false;
        }
        if self.args.headless {
            log_debug!("Running headless, not prompting for {what}.");
            return false;
        }
        true
    }

    /// Opens the directory of a file below the root.
    fn open_parent(&self, path: &str, what: &str) -> Result<(String, OwnedFd)> {
        let flags = ChaseFlags::MKDIR_0755 | ChaseFlags::WARN | ChaseFlags::NOFOLLOW;
        chase_and_open_parent_at(self.rfd.as_fd(), self.rfd.as_fd(), path, flags)
            .map_err(|e| log_error_errno!(e, "Failed to chase {what}"))
    }

    /// What to configure, None if it is there already.
    fn open_unconfigured(
        &self,
        path: &str,
        name: &str,
        what: &str,
    ) -> Result<Option<(String, OwnedFd)>> {
        let (f, pfd) = self.open_parent(path, name)?;
        if !should_configure(&self.args, pfd.as_fd(), &f)? {
            log_debug!("Found {name}, assuming {what} configured.");
            return Ok(None);
        }
        Ok(Some((f, pfd)))
    }

    /// Whether to take the file of the host, which makes no sense if that is what we configure.
    fn may_copy(&self, requested: bool) -> Result<bool> {
        let is_root = dir_fd_is_root(self.rfd.as_fd()).map_err(|e| {
            log_error_errno!(e, "Failed to check if directory file descriptor is root")
        })?;
        Ok(requested && !is_root)
    }

    fn copy_from_host(source: &str, pfd: BorrowedFd, f: &str, name: &str) -> Result<bool> {
        match copy_file_atomic_at(AT_FDCWD, source, pfd, f, 0o644, CopyFlags::empty()) {
            Ok(()) => {
                log_info!("Copied host's {name}.");
                Ok(true)
            }
            Err(Errno::ENOENT) => Ok(false),
            Err(e) => Err(log_error_errno!(e, "Failed to copy host's {name}")),
        }
    }

    fn write_file(&self, pfd: BorrowedFd, f: &str, contents: &str, name: &str) -> Result {
        let context = self.label_context.as_deref();
        write_string_file_full_label(pfd, f, contents, REPLACE_FILE, None, None, context)
            .map_err(|e| log_error_errno!(e, "Failed to write {name}"))?;
        log_info!("{name} written.");
        Ok(())
    }

    fn prompt_locale(&mut self) -> Result {
        if self.args.locale.is_some() || self.args.locale_messages.is_some() {
            return Ok(());
        }
        self.args.locale = read_credential_or_debug("firstboot.locale");
        self.args.locale_messages = read_credential_or_debug("firstboot.locale-messages");
        if self.args.locale.is_some() || self.args.locale_messages.is_some() {
            log_debug!("Acquired locale from credentials.");
            return Ok(());
        }
        if !self.args.prompt_locale {
            log_debug!("Prompting for locale was not requested.");
            return Ok(());
        }

        let locales =
            get_locales().map_err(|e| log_error_errno!(e, "Cannot query locales list"))?;
        match &locales[..] {
            [] => {
                log_debug!("No locales found, skipping locale selection.");
                return Ok(());
            }
            [l] if l == SYSTEMD_DEFAULT_LOCALE => {
                log_debug!(
                    "Only installed locale is default locale anyway, not setting locale explicitly."
                );
                return Ok(());
            }
            [l] => {
                log_debug!("Only a single locale available ({l}), selecting it as default.");
                self.args.locale = Some(l.clone());
                return Ok(());
            }
            _ => {}
        }
        if !self.may_prompt_for("locale", true) {
            return Ok(());
        }
        self.print_welcome();

        let flags =
            LocaleLangFromEfiFlags::REQUIRE_INSTALLED | LocaleLangFromEfiFlags::SUPPRESS_EN_US;
        let prefill = locale_lang_from_efi(flags).ok().flatten();
        let ask = |text: &str, prefill: Option<&str>| {
            prompt_loop(Prompt {
                text,
                emoji: Some(Glyph::World),
                prefill,
                menu: &locales,
                ellipsize_percentage: 60,
                n_columns: Some(3),
                column_width: Some(20),
                is_valid: Some(&mut |name| Ok(locale_is_ok(self.rfd.as_fd(), name))),
                flags: PromptFlags::MAY_SKIP | PromptFlags::SHOW_MENU,
                ..Default::default()
            })
        };
        let locale = ask(
            "Please enter the new system locale name or number",
            prefill.as_deref(),
        )?;
        let mut messages = None;
        if locale.is_some() {
            messages = ask(
                "Please enter the new system message locale name or number",
                None,
            )?;
        }
        // The same is what they are by default.
        self.args.locale_messages = messages.filter(|m| Some(m) != locale.as_ref());
        self.args.locale = locale;
        Ok(())
    }

    /// Returns whether the file was written.
    fn process_locale(&mut self) -> Result<bool> {
        const NAME: &str = "/etc/locale.conf";
        let Some((f, pfd)) =
            self.open_unconfigured(etc_locale_conf(), NAME, "locale information has been")?
        else {
            return Ok(false);
        };
        if self.may_copy(self.args.copy_locale)?
            && Self::copy_from_host(etc_locale_conf(), pfd.as_fd(), &f, NAME)?
        {
            return Ok(false);
        }
        self.prompt_locale()?;

        let mut locales = Vec::new();
        if let Some(l) = non_empty(&self.args.locale) {
            locales.push(format!("LANG={l}"));
        }
        if let Some(l) = non_empty(&self.args.locale_messages)
            && self.args.locale != self.args.locale_messages
        {
            locales.push(format!("LC_MESSAGES={l}"));
        }
        if locales.is_empty() {
            return Ok(false);
        }
        write_env_file_label::<&str, _>(
            pfd.as_fd(),
            &f,
            &[],
            &locales,
            WriteEnvFileFlags::LABEL,
            self.label_context.as_deref(),
        )
        .map_err(|e| log_error_errno!(e, "Failed to write {NAME}"))?;
        log_info!("{NAME} written.");
        Ok(true)
    }

    /// Whether the terminal is a virtual one, for which the keymap matters.
    fn on_local_console() -> bool {
        match getttyname_harder(stdio_fds()[1]) {
            Ok(ttyname) => {
                let b = tty_is_vc_resolve(&ttyname);
                log_debug!(
                    "Detected connection to local console: {}",
                    if b { "yes" } else { "no" }
                );
                b
            }
            Err(e) => {
                log_debug_errno!(e, "Cannot determine TTY we are connected, ignoring");
                false
            }
        }
    }

    fn prompt_keymap(&mut self) -> Result {
        if self.args.keymap.is_some() {
            return Ok(());
        }
        if let Some(km) = read_credential_or_debug("firstboot.keymap") {
            if keymap_is_valid(&km) {
                log_debug!("Acquired keymap from credential.");
                self.args.keymap = Some(km);
                return Ok(());
            }
            log_warning!("Keymap '{km}' supplied via credential is not valid, ignoring.");
        }

        let requested = if self.args.prompt_keymap_auto {
            Self::on_local_console()
        } else {
            self.args.prompt_keymap
        };
        if !self.may_prompt_for("keymap", requested) {
            return Ok(());
        }
        let kmaps = match get_keymaps() {
            Ok(kmaps) => kmaps,
            Err(e @ Errno::ENOENT) => {
                log_full_errno_field!(LOG_DEBUG, e, "No keymaps are installed.");
                return Ok(());
            }
            Err(e) => return Err(log_error_errno!(e, "Failed to read keymaps")),
        };
        self.print_welcome();

        let prefill = vconsole_keymap_from_efi().ok().flatten();
        self.args.keymap = prompt_loop(Prompt {
            text: "Please enter the new keymap name or number",
            emoji: Some(Glyph::Keyboard),
            prefill: prefill.as_deref(),
            menu: &kmaps,
            ellipsize_percentage: 60,
            n_columns: Some(3),
            column_width: Some(20),
            is_valid: Some(&mut |name| Ok(keymap_is_ok(self.rfd.as_fd(), name))),
            flags: PromptFlags::MAY_SKIP | PromptFlags::SHOW_MENU,
            ..Default::default()
        })?;
        Ok(())
    }

    /// Returns whether the file was written.
    fn process_keymap(&mut self) -> Result<bool> {
        const NAME: &str = "/etc/vconsole.conf";
        let Some((f, pfd)) =
            self.open_unconfigured(etc_vconsole_conf(), NAME, "console has been")?
        else {
            return Ok(false);
        };
        if self.may_copy(self.args.copy_keymap)?
            && Self::copy_from_host(etc_vconsole_conf(), pfd.as_fd(), &f, NAME)?
        {
            return Ok(false);
        }
        self.prompt_keymap()?;
        if non_empty(&self.args.keymap).is_none() {
            return Ok(false);
        }

        let vc = VCContext {
            keymap: self.args.keymap.clone(),
            toggle: None,
        };
        let xc = vconsole_convert_to_x11(&vc, None)
            .map_err(|e| log_error_errno!(e, "Failed to convert keymap data"))?;
        let mut keymap = Vec::new();
        vconsole_serialize(&vc, &xc, &mut keymap)
            .map_err(|e| log_error_errno!(e, "Failed to serialize keymap data"))?;
        write_vconsole_conf(pfd.as_fd(), &f, &keymap)
            .map_err(|e| log_error_errno!(e, "Failed to write {NAME}"))?;
        log_info!("{NAME} written.");
        Ok(true)
    }

    fn prompt_timezone(&mut self) -> Result {
        if self.args.timezone.is_some() {
            return Ok(());
        }
        if let Some(tz) = read_credential_or_debug("firstboot.timezone") {
            if timezone_is_valid(&tz) {
                log_debug!("Acquired timezone from credential.");
                self.args.timezone = Some(tz);
                return Ok(());
            }
            log_warning!("Timezone '{tz}' supplied via credential is not valid, ignoring.");
        }
        if !self.may_prompt_for("timezone", self.args.prompt_timezone) {
            return Ok(());
        }
        let zones =
            get_timezones().map_err(|e| log_error_errno!(e, "Cannot query timezone list"))?;
        self.print_welcome();

        self.args.timezone = prompt_loop(Prompt {
            text: "Please enter the new timezone name or number",
            emoji: Some(Glyph::Clock),
            menu: &zones,
            ellipsize_percentage: 30,
            n_columns: Some(3),
            column_width: Some(20),
            is_valid: Some(&mut |name| Ok(timezone_is_valid(name))),
            flags: PromptFlags::MAY_SKIP | PromptFlags::SHOW_MENU,
            ..Default::default()
        })?;
        Ok(())
    }

    fn process_timezone(&mut self) -> Result {
        let Some((f, pfd)) =
            self.open_unconfigured(etc_localtime(), "/etc/localtime", "timezone has been")?
        else {
            return Ok(());
        };
        let context = self.label_context.clone();
        let create = |target: &str| {
            symlinkat_atomic_full_label(
                target,
                pfd.as_fd(),
                &f,
                SymlinkFlags::LABEL,
                context.as_deref(),
            )
            .map_err(|e| log_error_errno!(e, "Failed to create /etc/localtime symlink"))
        };
        if self.may_copy(self.args.copy_timezone)? {
            match readlink_malloc(etc_localtime()) {
                Ok(s) => {
                    create(&s)?;
                    log_info!("Copied host's /etc/localtime.");
                    return Ok(());
                }
                Err(Errno::ENOENT) => {}
                Err(e) => return Err(log_error_errno!(e, "Failed to read host's /etc/localtime")),
            }
        }
        self.prompt_timezone()?;
        let Some(tz) = non_empty(&self.args.timezone) else {
            return Ok(());
        };

        create(&path_make_relative_parent(
            etc_localtime(),
            &format!("{ZONEINFO_DIR}/{tz}"),
        )?)?;
        log_info!("/etc/localtime written");
        Ok(())
    }

    fn prompt_hostname(&mut self) -> Result {
        if self.args.hostname.is_some() {
            return Ok(());
        }
        if let Some(hn) = read_credential_or_debug("firstboot.hostname") {
            if hostname_is_valid(&hn, ValidHostnameFlags::TRAILING_DOT | HOSTNAME_WILDCARDS) {
                log_debug!("Acquired hostname from credentials.");
                self.args.hostname = Some(hostname_cleanup(&hn));
                return Ok(());
            }
            log_warning!("Hostname '{hn}' supplied via credential is not valid, ignoring.");
        }
        if !self.may_prompt_for("hostname", self.args.prompt_hostname) {
            return Ok(());
        }
        self.print_welcome();

        let hostname = prompt_loop(Prompt {
            text: "Please enter the new hostname",
            emoji: Some(Glyph::Label),
            ellipsize_percentage: 100,
            n_columns: Some(3),
            column_width: Some(20),
            is_valid: Some(&mut |name| {
                Ok(hostname_is_valid(name, ValidHostnameFlags::TRAILING_DOT))
            }),
            flags: PromptFlags::MAY_SKIP,
            ..Default::default()
        })?;
        self.args.hostname = hostname.map(|h| hostname_cleanup(&h));
        Ok(())
    }

    /// With the wildcards replaced, so that later changes of the word lists do not change the name.
    fn resolve_hostname(template: &str) -> Option<String> {
        let resolved = match hostname_substitute_wildcards(template) {
            Ok(resolved) => resolved,
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to resolve wildcards in hostname '{template}', writing it verbatim"
                );
                return None;
            }
        };
        if !hostname_is_valid(&resolved, ValidHostnameFlags::TRAILING_DOT) {
            log_warning!(
                "Resolved hostname '{resolved}' is invalid, writing template '{template}' verbatim instead."
            );
            return None;
        }
        Some(resolved)
    }

    fn set_via_hostnamed(hostname: &str) -> bool {
        let mut vl = match Varlink::connect_address("/run/systemd/io.systemd.Hostname") {
            Ok(vl) => vl,
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to connect to systemd-hostnamed, writing /etc/hostname directly"
                );
                return false;
            }
        };
        let parameters = Builder::new().string("newValue", hostname);
        match vl.call_full("io.systemd.Hostname.SetStaticHostname", parameters) {
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to call io.systemd.Hostname.SetStaticHostname, writing /etc/hostname directly"
                );
                false
            }
            Ok(reply) => match reply.error_id {
                Some(id) => {
                    let e = error_to_errno(&id, &reply.parameters);
                    log_warning_errno_field!(
                        e,
                        "Failed to set static hostname, writing /etc/hostname directly: {id}"
                    );
                    false
                }
                None => {
                    log_info!("Static hostname configured via systemd-hostnamed.");
                    true
                }
            },
        }
    }

    fn process_hostname(&mut self) -> Result {
        const NAME: &str = "/etc/hostname";
        // Unlike the others this may be a symlink.
        let flags = ChaseFlags::MKDIR_0755 | ChaseFlags::WARN;
        let (f, pfd) =
            chase_and_open_parent_at(self.rfd.as_fd(), self.rfd.as_fd(), etc_hostname(), flags)
                .map_err(|e| log_error_errno!(e, "Failed to chase {NAME}"))?;
        if !should_configure(&self.args, pfd.as_fd(), &f)? {
            log_debug!("Found {NAME}, assuming hostname has been configured.");
            return Ok(());
        }
        self.prompt_hostname()?;
        let Some(template) = non_empty(&self.args.hostname) else {
            return Ok(());
        };

        // Another system has another machine ID, so its name is resolved at each boot instead.
        let resolved = if self.args.root.is_none() {
            Self::resolve_hostname(template)
        } else {
            None
        };
        if let Some(resolved) = &resolved
            && Self::set_via_hostnamed(resolved)
        {
            return Ok(());
        }
        self.write_file(
            pfd.as_fd(),
            &f,
            resolved.as_deref().unwrap_or(template),
            NAME,
        )
    }

    fn process_machine_id(&self) -> Result {
        const NAME: &str = "/etc/machine-id";
        let Some((_, pfd)) = self.open_unconfigured(NAME, NAME, "machine-id has been")? else {
            return Ok(());
        };
        let Some(id) = &self.args.machine_id else {
            log_debug!("Initialization of machine-id was not requested, skipping.");
            return Ok(());
        };
        self.write_file(pfd.as_fd(), "machine-id", &id.to_string(), NAME)
    }

    fn process_machine_tags(&mut self) -> Result {
        const NAME: &str = "/etc/machine-info";
        let (f, pfd) = self.open_parent(NAME, "/etc/machine-info parent")?;
        if !should_configure(&self.args, pfd.as_fd(), &f)? {
            log_debug!("Found {NAME}, assuming machine tags have been configured.");
            return Ok(());
        }
        if self.args.machine_tags.is_none()
            && let Some(tags) = read_credential_or_debug("firstboot.machine-tags")
        {
            match machine_tags_from_string(&tags, false) {
                Ok(l) => {
                    log_debug!("Acquired machine tags list from credentials.");
                    self.args.machine_tags = Some(l).filter(|l| !l.is_empty());
                }
                Err(e) => {
                    log_warning_errno!(
                        e,
                        "Failed to parse machine tags '{tags}', ignoring credential"
                    );
                }
            }
        }
        let Some(tags) = &self.args.machine_tags else {
            log_debug!("Initialization of machine tags was not requested, skipping.");
            return Ok(());
        };
        let c = format!("TAGS=\"{}\"\n", tags.join(":"));
        self.write_file(pfd.as_fd(), "machine-info", &c, NAME)
    }

    fn process_kernel_cmdline(&self) -> Result {
        const NAME: &str = "/etc/kernel/cmdline";
        let Some((_, pfd)) = self.open_unconfigured(NAME, NAME, "kernel command line has been")?
        else {
            return Ok(());
        };
        let Some(cmdline) = &self.args.kernel_cmdline else {
            log_debug!("Creation of {NAME} was not requested, skipping.");
            return Ok(());
        };
        self.write_file(pfd.as_fd(), "cmdline", cmdline, NAME)
    }

    fn reset_one(&self, path: &str) -> Result {
        let flags = ChaseFlags::WARN | ChaseFlags::NOFOLLOW;
        let (f, pfd) =
            match chase_and_open_parent_at(self.rfd.as_fd(), self.rfd.as_fd(), path, flags) {
                Ok(r) => r,
                Err(Errno::ENOENT) => return Ok(()),
                Err(e) => return Err(log_error_errno!(e, "Failed to resolve {path}")),
            };
        match unlinkat(&pfd, f.as_str(), UnlinkatFlags::NoRemoveDir) {
            Ok(()) => {
                log_info!("Removed {path}");
                Ok(())
            }
            Err(Errno::ENOENT) => Ok(()),
            Err(e) => Err(log_error_errno!(e, "Failed to remove {path}")),
        }
    }

    fn process_reset(&self) -> Result {
        if !self.args.reset {
            return Ok(());
        }
        [
            etc_locale_conf(),
            etc_vconsole_conf(),
            etc_hostname(),
            "/etc/machine-id",
            "/etc/kernel/cmdline",
            etc_localtime(),
        ]
        .iter()
        .try_for_each(|p| self.reset_one(p))
    }

    fn bus(&mut self) -> Result<&Bus> {
        match &mut self.bus {
            Some(bus) => Ok(bus),
            bus => {
                let (transport, scope) = (BusTransport::Local, RuntimeScope::System);
                Ok(bus.insert(
                    bus_connect_transport_systemd(transport, None, scope)
                        .map_err(|e| bus_log_connect_error(e, transport, scope))?,
                ))
            }
        }
    }

    fn reload_system_manager(&mut self) -> Result {
        bus_service_manager_reload(self.bus()?)?;
        log_info!("Requested manager reload to apply locale configuration.");
        Ok(())
    }

    fn reload_vconsole(&mut self) -> Result {
        let bus = self.bus()?;
        let mut w =
            bus_wait_for_jobs_new(bus).map_err(|e| log_error_errno!(e, "Could not watch jobs"))?;
        let args = ("systemd-vconsole-setup.service", "replace");
        let reply = bus_call_method(bus, &BUS_SYSTEMD_MGR, "RestartUnit", &args).map_err(|e| {
            log_error_errno_field!(
                e.errno(),
                "Failed to issue method call: {}",
                e.bus_error_message()
            )
        })?;
        let object: String = reply
            .read()
            .map_err(|e| log_error_errno!(e, "Failed to parse bus message"))?;
        bus_wait_for_jobs_one(&mut w, &object, WaitJobsFlags::LOG_ERROR, &[]).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to wait for systemd-vconsole-setup.service/restart"
            )
        })
    }

    fn process(&mut self, offline: bool) -> Result {
        // This depends on the root directory.
        let rfd = self.rfd.as_fd();
        if let Some(keymap) = self
            .args
            .keymap
            .as_deref()
            .filter(|k| !keymap_is_ok(rfd, k))
        {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Keymap {keymap} is not installed."
            ));
        }
        for locale in [&self.args.locale, &self.args.locale_messages]
            .into_iter()
            .flatten()
        {
            if !locale_is_ok(rfd, locale) {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Locale {locale} is not installed."
                ));
            }
        }
        if let Some(shell) = &self.args.root_shell {
            root_account::find_shell(rfd, shell)?;
        }

        self.process_reset()?;
        if self.process_locale()? && !offline {
            let _ = self.reload_system_manager();
        }
        if self.process_keymap()? && !offline {
            let _ = self.reload_vconsole();
        }
        self.process_timezone()?;
        self.process_hostname()?;
        self.process_root_account()?;
        self.process_kernel_cmdline()?;
        self.process_machine_id()?;
        self.process_machine_tags()
    }
}

/// The kernel command line tells whether to ask when the system itself is set up, as opposed to some
/// other tree.
fn honor_kernel_command_line(args: &mut Args) -> Result {
    let mode = firstboot_mode_from_cmdline().map_err(|(e, bad)| {
        let bad = bad
            .map(|bad| format!(" (invalid value '{bad}')"))
            .unwrap_or_default();
        log_error_errno!(
            e,
            "Failed to parse systemd.firstboot= kernel command line argument{bad}"
        )
    })?;
    match mode {
        FirstBootMode::No => {
            log_debug!(
                "Found systemd.firstboot=no kernel command line argument, turning off all prompts."
            );
            args.set_prompts(false);
        }
        FirstBootMode::Headless => {
            log_debug!(
                "Found systemd.firstboot=headless kernel command line argument, skipping interactive prompts but keeping non-interactive auto-configuration."
            );
            args.headless = true;
        }
        FirstBootMode::Interactive => {}
    }
    Ok(())
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    let Some(mut args) = parse_argv(argv)? else {
        return Ok(0);
    };
    log_setup();
    umask(Mode::from_bits_truncate(0o022));

    let offline = args.root.is_some() || args.image.is_some();
    if !offline {
        honor_kernel_command_line(&mut args)?;
    }
    mac_init()?;

    let mut _loop_device = None;
    let rfd = if let Some(image) = &args.image {
        let flags = DissectImageFlags::GENERIC_ROOT
            | DissectImageFlags::REQUIRE_ROOT
            | DissectImageFlags::VALIDATE_OS
            | DissectImageFlags::RELAX_VAR_CHECK
            | DissectImageFlags::FSCK
            | DissectImageFlags::GROWFS
            | DissectImageFlags::ALLOW_USERSPACE_VERITY;
        let (mounted_dir, rfd, device) =
            mount_image_privately_interactively(image, args.image_policy.as_ref(), flags)?;
        args.root = Some(mounted_dir);
        _loop_device = Some(device);
        rfd
    } else {
        let root = empty_to_root(args.root.as_deref());
        open(root, OFlag::O_DIRECTORY | OFlag::O_CLOEXEC, Mode::empty())
            .map_err(|e| log_error_errno!(e, "Failed to open {root}"))?
    };
    let root = args.root.as_deref();
    let label_context = mac_label_context_new(root).map_err(|e| {
        let root = root.unwrap_or_default();
        log_error_errno!(e, "Failed to initialize label context for root '{root}'")
    })?;
    let _prefix = args
        .image
        .as_ref()
        .or(args.root.as_ref())
        .map(|p| LogPrefix::set(p));

    let mut c = FirstBoot {
        args,
        rfd,
        label_context: label_context.map(Rc::new),
        welcome_done: false,
        mute_console_link: None,
        bus: None,
    };
    let r = c.process(offline);

    if let Some(mut link) = c.mute_console_link.take() {
        let _ = link.flush();
    }
    chrome_hide();
    if c.welcome_done {
        println!(
            "\n{}Exiting first boot settings tool.{}\n",
            ansi_grey(),
            ansi_normal()
        );
        let _ = stdout().flush();
    }
    if let Some(bus) = c.bus.take() {
        bus.flush_close();
    }
    r.map(|()| 0)
}

fn main() -> ExitCode {
    main_function(run)
}
