//! bootctl: `src/bootctl/bootctl.c`

#[macro_use(println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libcrypto.so.4";
    suggested: "libcryptsetup.so.12";
}

mod bootctl_cleanup;
mod bootctl_install;
mod bootctl_link;
mod bootctl_random_seed;
mod bootctl_reboot_to_firmware;
mod bootctl_set_efivar;
mod bootctl_status;
mod bootctl_uki;
mod bootctl_unlink;
mod bootctl_util;
mod bootspec_util;
mod root;

use std::ffi::OsString;
use std::process::ExitCode;

use nix::mount::MntFlags;
use sd_basic::blockdev_util::block_get_whole_disk;
use sd_basic::devnum_util::{device_path_make_canonical, format_devnum};
use sd_basic::efi_loader::{
    efi_loader_entry_resource_filename_valid, efi_loader_entry_title_valid,
    efi_loader_get_device_part_uuid, efi_stub_get_device_part_uuid,
};
use sd_basic::efivars::{efi_get_variable_path, efi_loader_variable};
use sd_basic::escape::cescape;
use sd_basic::id128::Id128;
use sd_basic::image_policy::{ImagePolicy, parse_image_policy_argument};
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_INFO};
use sd_basic::mount_util::umount_recursive;
use sd_basic::parse_util::{parse_size, safe_atou, safe_atou64};
use sd_basic::path_util::{path_equal, path_extract_filename, path_join};
use sd_basic::string_util::{StringSafeFlags, VersionFlags, string_is_safe, version_is_valid};
use sd_basic::virt::running_in_chroot;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error, log_error_errno, log_error_errno_field,
    log_full, log_full_errno_field, string_table,
};
use sd_boot_shared::boot_entry::{BootEntryToken, BootEntryTokenType, parse_boot_entry_token_type};
use sd_boot_shared::find_esp::{BootPartition, find_esp_and_warn, find_xbootldr_and_warn};
use sd_dissect::blockdev_util::blockdev_get_root;
use sd_dissect::dissect_image::{DissectImageFlags, mount_image_privately_interactively};
use sd_shared::crypto_util::{
    CertificateSource, KeySource, parse_openssl_certificate_source_argument,
    parse_openssl_key_source_argument,
};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function_with_positive_failure};
use sd_shared::options::{
    CERTIFICATE_SOURCE, ENTRY_TOKEN, HELP, INTROSPECT_CLI, JSON, MAKE_ENTRY_DIRECTORY, NO_PAGER,
    Opt, PRIVATE_KEY_SOURCE, VERSION, option, option_certificate, option_group,
    option_help_verbatim, option_long, option_private_key,
};
use sd_shared::pager::PagerFlags;
use sd_shared::parse_argument::{
    parse_boolean_argument, parse_json_argument, parse_path_argument,
    parse_tristate_argument_with_auto,
};
use sd_shared::verbs::{
    Cli, CommandDescription, VERB_ANY, VerbFlags, command, verb, verb_group, verb_noarg,
};
use sd_varlink::interfaces::varlink_io_systemd_boot_control::VL_INTERFACE_IO_SYSTEMD_BOOT_CONTROL;
use sd_varlink::interfaces::varlink_io_systemd_sys_update_notify::VL_INTERFACE_IO_SYSTEMD_SYS_UPDATE_NOTIFY;
use sd_varlink::json::{self, DispatchFlags, FormatFlags, Value};
use sd_varlink::varlink_util::varlink_server_new;
use sd_varlink::{InvocationFlags, Server, ServerFlags};

use bootctl_cleanup::verb_cleanup;
use bootctl_install::{
    EFI_BOOT_OPTION_DESCRIPTION_MAX, verb_install, verb_is_installed, verb_remove,
    vl_method_install,
};
use bootctl_link::{
    verb_link, verb_link_auto, vl_method_link, vl_method_link_auto, vl_method_on_completed_update,
};
use bootctl_random_seed::verb_random_seed;
use bootctl_reboot_to_firmware::{
    verb_reboot_to_firmware, vl_method_get_reboot_to_firmware, vl_method_set_reboot_to_firmware,
};
use bootctl_set_efivar::verb_set_efivar;
use bootctl_status::{verb_list, verb_status, vl_method_list_boot_entries};
use bootctl_uki::{verb_kernel_identify, verb_kernel_inspect};
use bootctl_unlink::{verb_unlink, vl_method_unlink};
use bootctl_util::get_efi_arch;
use bootspec_util::entry_commit_valid;

/// Space for the boot loader to write to, and for logs.
pub const KEEP_FREE_BYTES_DEFAULT: u64 = 5 * 1024 * 1024;

string_table! {
    /// Where the boot loader that is installed comes from, if we work on another root file system.
    pub enum InstallSource {
        Image = "image",
        Host = "host",
        /// The image, but the host if it is not there
        Auto = "auto",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GracefulMode {
    No,
    Yes,
    /// In a chroot, where nothing about the firmware can be expected to work
    Force,
}

pub struct Args {
    graceful: GracefulMode,
    chroot_checked: bool,
    /// As given, or where it was found
    esp_path: Option<String>,
    xbootldr_path: Option<String>,
    print_esp_path: bool,
    print_dollar_boot_path: bool,
    print_loader_path: bool,
    print_stub_path: bool,
    print_efi_architecture: bool,
    print_root_device: u32,
    touch_variables: Option<bool>,
    install_random_seed: bool,
    pager_flags: PagerFlags,
    quiet: bool,
    make_entry_directory: Option<bool>,
    entry_token: BootEntryToken,
    json_format_flags: FormatFlags,
    arch_all: bool,
    root: Option<String>,
    image: Option<String>,
    image_policy: Option<ImagePolicy>,
    install_source: InstallSource,
    efi_boot_option_description: Option<String>,
    efi_boot_option_description_with_device: bool,
    dry_run: bool,
    varlink: bool,
    secure_boot_auto_enroll: bool,
    certificate: Option<String>,
    certificate_source: CertificateSource,
    private_key: Option<String>,
    private_key_source: KeySource,
    oldest: bool,
    keep_free: u64,
    entry_title: Option<String>,
    entry_version: Option<String>,
    entry_commit: u64,
    extras: Vec<String>,
    tries_left: Option<u32>,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            graceful: GracefulMode::No,
            chroot_checked: false,
            esp_path: None,
            xbootldr_path: None,
            print_esp_path: false,
            print_dollar_boot_path: false,
            print_loader_path: false,
            print_stub_path: false,
            print_efi_architecture: false,
            print_root_device: 0,
            touch_variables: None,
            install_random_seed: true,
            pager_flags: PagerFlags::empty(),
            quiet: false,
            make_entry_directory: Some(false),
            entry_token: BootEntryToken::default(),
            json_format_flags: FormatFlags::OFF,
            arch_all: false,
            root: None,
            image: None,
            image_policy: None,
            install_source: InstallSource::Auto,
            efi_boot_option_description: None,
            efi_boot_option_description_with_device: false,
            dry_run: false,
            varlink: false,
            secure_boot_auto_enroll: false,
            certificate: None,
            certificate_source: CertificateSource::default(),
            private_key: None,
            private_key_source: KeySource::default(),
            oldest: false,
            keep_free: KEEP_FREE_BYTES_DEFAULT,
            entry_title: None,
            entry_version: None,
            entry_commit: 0,
            extras: Vec::new(),
            tries_left: None,
        }
    }
}

const OPTIONS: &[Opt] = &[
    option_group("Block Device Discovery Commands"),
    option(
        "p",
        "print-esp-path",
        "",
        "Print path to the EFI System Partition mount point",
    ),
    option_long("print-path", "", ""),
    option(
        "x",
        "print-boot-path",
        "",
        "Print path to the $BOOT partition mount point",
    ),
    option_long(
        "print-loader-path",
        "",
        "Print path to currently booted boot loader binary",
    ),
    option_long(
        "print-stub-path",
        "",
        "Print path to currently booted unified kernel binary",
    ),
    option(
        "R",
        "print-root-device",
        "",
        "Print path to the block device node backing the root file system (returns e.g. /dev/nvme0n1p5)",
    ),
    option_help_verbatim(
        "-RR",
        "Print path to the whole disk block device node backing the root FS (returns e.g. /dev/nvme0n1)",
    ),
    option_long(
        "print-efi-architecture",
        "",
        "Print the local EFI architecture string",
    ),
    option_group("Options"),
    HELP,
    VERSION,
    option_long("esp-path", "PATH", "Path to the EFI System Partition (ESP)"),
    option_long("path", "PATH", ""),
    option_long("boot-path", "PATH", "Path to the $BOOT partition"),
    option_long("root", "PATH", "Operate on an alternate filesystem root"),
    option_long("image", "PATH", "Operate on disk image as filesystem root"),
    option_long(
        "image-policy",
        "POLICY",
        "Specify disk image dissection policy",
    ),
    option_long(
        "install-source",
        "SOURCE",
        "Where to pick files when using --root=/--image= (auto, image, host)",
    ),
    option_long("variables", "BOOL", "Whether to modify EFI variables"),
    option_long("no-variables", "", ""),
    option_long(
        "random-seed",
        "BOOL",
        "Whether to create random-seed file during install",
    ),
    NO_PAGER,
    option_long(
        "graceful",
        "",
        "Don't fail when the ESP cannot be found or EFI variables cannot be written",
    ),
    option("q", "quiet", "", "Suppress output"),
    ENTRY_TOKEN,
    MAKE_ENTRY_DIRECTORY,
    option_long("make-machine-id-directory", "BOOL", ""),
    JSON,
    option_long(
        "all-architectures",
        "",
        "Install all supported EFI architectures",
    ),
    option_long(
        "efi-boot-option-description",
        "DESCRIPTION",
        "Description of the entry in the boot option list",
    ),
    option_long(
        "efi-boot-option-description-with-device",
        "BOOL",
        "Suffix description with disk vendor/model/serial",
    ),
    option("n", "dry-run", "", "Dry run (unlink and cleanup)"),
    option_long(
        "secure-boot-auto-enroll",
        "BOOL",
        "Set up secure boot auto-enrollment",
    ),
    option_private_key("Private key for Secure Boot auto-enrollment"),
    PRIVATE_KEY_SOURCE,
    option_certificate(
        "PEM certificate to use when setting up Secure Boot auto-enrollment, or a provider-specific designation if \
         --certificate-source= is used",
    ),
    CERTIFICATE_SOURCE,
    option_long("oldest", "BOOL", "Delete oldest boot menu entry"),
    option_long(
        "keep-free",
        "BYTES",
        "How much space to keep free on ESP/XBOOTLDR",
    ),
    option_long(
        "entry-title",
        "TITLE",
        "Selects the entry title for the new boot menu entry",
    ),
    option_long(
        "entry-version",
        "VERSION",
        "Selects the entry version for the new boot menu entry",
    ),
    option_long(
        "entry-commit",
        "NR",
        "Selects the entry commit version for the new boot menu entry",
    ),
    option(
        "X",
        "extra",
        "PATH",
        "Pass extra resource (confext, sysext, credential) to the invoked UKI of the boot menu entry",
    ),
    option_long(
        "tries-left",
        "NR",
        "Set boot menu entries tries-left counter to the specified value",
    ),
    INTROSPECT_CLI,
];

const NO_FLAGS: VerbFlags = VerbFlags::empty();

static CLI: Cli<Args> = Cli {
    items: &[
        command(CommandDescription {
            names: &["bootctl"],
            abstract_: "Control EFI firmware boot settings and manage boot loader.",
            man_pages: &["bootctl(1)"],
            ..CommandDescription::EMPTY
        }),
        verb(verb_help, "help", &[], VERB_ANY, VERB_ANY, NO_FLAGS, ""),
        verb_group("Generic EFI Firmware/Boot Loader Commands"),
        verb(
            verb_status,
            "status",
            &[],
            VERB_ANY,
            1,
            VerbFlags::DEFAULT,
            "Show status of installed boot loader and EFI variables",
        ),
        verb(
            verb_reboot_to_firmware,
            "reboot-to-firmware",
            &["[BOOL]"],
            VERB_ANY,
            2,
            NO_FLAGS,
            "Query or set reboot-to-firmware EFI flag",
        ),
        verb_group("Boot Loader Specification Commands"),
        verb_noarg(verb_list, "list", "List boot loader entries"),
        verb(
            verb_unlink,
            "unlink",
            &["ID"],
            VERB_ANY,
            2,
            NO_FLAGS,
            "Remove boot loader entry",
        ),
        verb(
            verb_link,
            "link",
            &["KERNEL"],
            2,
            2,
            NO_FLAGS,
            "Create boot loader entry for specified kernel",
        ),
        verb_noarg(
            verb_link_auto,
            "link-auto",
            "Create boot loader entry for the kernel and extra resources staged in /var/lib/systemd/uki/",
        ),
        verb_noarg(
            verb_cleanup,
            "cleanup",
            "Remove files in ESP not referenced in any boot entry",
        ),
        verb_group("Boot Loader Interface Commands"),
        verb(
            verb_set_efivar,
            "set-default",
            &["ID"],
            2,
            2,
            NO_FLAGS,
            "Set default boot loader entry",
        ),
        verb(
            verb_set_efivar,
            "set-oneshot",
            &["ID"],
            2,
            2,
            NO_FLAGS,
            "Set default boot loader entry, for next boot only",
        ),
        verb(
            verb_set_efivar,
            "set-sysfail",
            &["ID"],
            2,
            2,
            NO_FLAGS,
            "Set boot loader entry used in case of a system failure",
        ),
        verb(
            verb_set_efivar,
            "set-timeout",
            &["SECONDS"],
            2,
            2,
            NO_FLAGS,
            "Set the menu timeout",
        ),
        verb(
            verb_set_efivar,
            "set-timeout-oneshot",
            &["SECONDS"],
            2,
            2,
            NO_FLAGS,
            "Set the menu timeout for the next boot only",
        ),
        verb(
            verb_set_efivar,
            "set-preferred",
            &["ID"],
            2,
            2,
            NO_FLAGS,
            "",
        ),
        verb_group("systemd-boot Commands"),
        verb(
            verb_install,
            "install",
            &[],
            VERB_ANY,
            1,
            NO_FLAGS,
            "Install systemd-boot to the ESP and EFI variables",
        ),
        verb(
            verb_install,
            "update",
            &[],
            VERB_ANY,
            1,
            NO_FLAGS,
            "Update systemd-boot in the ESP and EFI variables",
        ),
        verb_noarg(
            verb_remove,
            "remove",
            "Remove systemd-boot from the ESP and EFI variables",
        ),
        verb_noarg(
            verb_is_installed,
            "is-installed",
            "Test whether systemd-boot is installed in the ESP",
        ),
        verb_noarg(
            verb_random_seed,
            "random-seed",
            "Initialize or refresh random seed in ESP and EFI variables",
        ),
        verb_group("Kernel Image Commands"),
        verb(
            verb_kernel_identify,
            "kernel-identify",
            &["KERNEL-IMAGE"],
            2,
            2,
            NO_FLAGS,
            "Identify kernel image type",
        ),
        verb(
            verb_kernel_inspect,
            "kernel-inspect",
            &["KERNEL-IMAGE"],
            2,
            2,
            NO_FLAGS,
            "Prints details about the kernel image",
        ),
    ],
    options: OPTIONS,
};

/// XBOOTLDR if there is one, else the ESP.
pub fn arg_dollar_boot_path(args: &Args) -> Option<&str> {
    args.xbootldr_path.as_deref().or(args.esp_path.as_deref())
}

pub fn arg_graceful(args: &mut Args) -> GracefulMode {
    if !args.chroot_checked && running_in_chroot() == Ok(true) {
        if args.graceful == GracefulMode::No {
            log_full!(
                if args.quiet { LOG_DEBUG } else { LOG_INFO },
                "Running in a chroot, enabling --graceful."
            );
        }
        args.graceful = GracefulMode::Force;
    }
    args.chroot_checked = true;
    args.graceful
}

/// Finds the ESP and remembers its path. Without `unprivileged_mode` that depends on who we are.
pub fn acquire_esp(
    args: &mut Args,
    unprivileged_mode: Option<bool>,
    graceful: bool,
) -> Result<BootPartition> {
    let p = find_esp_and_warn(args.root.as_deref(), args.esp_path.as_deref(), unprivileged_mode).map_err(
        |e| match e {
            Errno::ENOKEY if graceful => log_full_errno_field!(
                if args.quiet { LOG_DEBUG } else { LOG_INFO },
                e,
                "Couldn't find EFI system partition, skipping."
            ),
            Errno::ENOKEY => log_error_errno_field!(
                e,
                "Couldn't find EFI system partition. It is recommended to mount it to /boot/ or /efi/.\n\
                     Alternatively, use --esp-path= to specify path to mount point."
            ),
            e => e,
        },
    )?;
    log_debug!("Using EFI System Partition at {}.", p.path);
    args.esp_path = Some(p.path.clone());
    Ok(p)
}

/// Finds the XBOOTLDR partition and remembers its path. `None` if there is no other one than the ESP.
pub fn acquire_xbootldr(
    args: &mut Args,
    unprivileged_mode: Option<bool>,
) -> Result<Option<BootPartition>> {
    let p = match find_xbootldr_and_warn(
        args.root.as_deref(),
        args.xbootldr_path.as_deref(),
        unprivileged_mode,
    ) {
        Err(Errno::ENOKEY) => None,
        r => Some(r?).filter(|p| {
            !args
                .esp_path
                .as_deref()
                .is_some_and(|esp| path_equal(&p.path, esp))
        }),
    };
    match &p {
        Some(p) => log_debug!("Using XBOOTLDR partition at {} as $BOOT.", p.path),
        None if args.esp_path.is_some() => {
            log_debug!("Didn't find an XBOOTLDR partition, using the ESP as $BOOT.");
        }
        None => log_debug!("Found neither an XBOOTLDR partition, nor an ESP."),
    }
    args.xbootldr_path = p.as_ref().map(|p| p.path.clone());
    Ok(p)
}

pub fn dispatch_boot_entry_token_type(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    target: &mut Option<BootEntryTokenType>,
) -> Result {
    json::dispatch_enum(name, v, flags, target, BootEntryTokenType::from_string)
}

fn print_loader_or_stub_path(args: &mut Args) -> Result<i32> {
    let (what, variable, part_uuid): (_, _, fn() -> Result<Id128>) = if args.print_loader_path {
        (
            "loader",
            "LoaderImageIdentifier",
            efi_loader_get_device_part_uuid,
        )
    } else {
        ("stub", "StubImageIdentifier", efi_stub_get_device_part_uuid)
    };
    let uuid = part_uuid().map_err(|e| match e {
        Errno::ENOENT => log_error_synthetic!(e, "No {what} partition UUID passed."),
        e => log_error_errno!(e, "Unable to determine {what} partition UUID"),
    })?;
    let p = efi_get_variable_path(&efi_loader_variable(variable)).map_err(|e| match e {
        Errno::ENOENT => log_error_synthetic!(e, "No {what} EFI binary path passed."),
        e => log_error_errno!(e, "Unable to determine {what} EFI binary path"),
    })?;

    let mut found = Some(acquire_esp(args, Some(false), false)?).filter(|p| p.uuid == uuid);
    // Kernels can be on either of them.
    if found.is_none() && args.print_stub_path {
        found = acquire_xbootldr(args, Some(false))?.filter(|p| p.uuid == uuid);
    }
    let Some(found) = found else {
        return Err(log_error_synthetic!(
            Errno::ENOENT,
            "Failed to discover partition {uuid} among mounted boot partitions."
        ));
    };
    println!("{}", path_join(&[&found.path, &p]));
    Ok(0)
}

fn print_root_device(args: &Args) -> Result<i32> {
    let Some(mut devno) = blockdev_get_root(LOG_ERR)? else {
        log_error!("Root file system not backed by a (single) whole block device.");
        return Ok(80); // so that callers can tell this from other failures
    };
    if args.print_root_device > 1 {
        match block_get_whole_disk(devno) {
            Ok(whole) => devno = whole,
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Unable to find whole block device for root block device, ignoring"
                );
            }
        }
    }
    let path = device_path_make_canonical(libc::S_IFBLK, devno).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to format canonical device path for devno '{}'",
            format_devnum(devno)
        )
    })?;
    println!("{path}");
    Ok(0)
}

fn verb_help(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    CLI.command_print_help(Some(args.pager_flags))
}

fn parse_extra(args: &mut Args, arg: &str) -> Result {
    if arg.is_empty() {
        args.extras.clear();
        return Ok(());
    }
    let x = parse_path_argument(arg, false)?.unwrap_or_default();
    let filename = path_extract_filename(&x)
        .map_err(|e| log_error_errno!(e, "Failed to extract filename from '{x}'"))?;
    if !efi_loader_entry_resource_filename_valid(&filename) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Extra filename '{filename}' is not suitable for reference in a boot menu entry."
        ));
    }
    if !args.extras.contains(&x) {
        args.extras.push(x);
    }
    Ok(())
}

/// Returns what is left of the command line, or `None` if there is nothing more to do.
#[expect(clippy::too_many_lines, reason = "one arm for each option, as in C")]
fn parse_argv(argv: Vec<OsString>, args: &mut Args) -> Result<Option<Vec<String>>> {
    let mut opts = CLI.option_parser(argv);
    while let Some(option) = opts.option_parse()? {
        let arg = || opts.arg();
        let text = || Some(arg().to_owned());
        let bool_arg = || parse_boolean_argument(&format!("--{option}="), Some(arg()));
        match option {
            "print-esp-path" | "print-path" => args.print_esp_path = true,
            "print-boot-path" => args.print_dollar_boot_path = true,
            "print-loader-path" => args.print_loader_path = true,
            "print-stub-path" => args.print_stub_path = true,
            "print-root-device" => args.print_root_device += 1,
            "print-efi-architecture" => args.print_efi_architecture = true,
            "help" => return CLI.command_print_help(Some(args.pager_flags)).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "esp-path" | "path" => args.esp_path = text(),
            "boot-path" => args.xbootldr_path = text(),
            "root" => args.root = parse_path_argument(arg(), true)?,
            "image" => args.image = parse_path_argument(arg(), false)?,
            "image-policy" => args.image_policy = Some(parse_image_policy_argument(arg())?),
            "install-source" => {
                args.install_source = InstallSource::from_string(arg()).ok_or_else(|| {
                    log_error_errno_field!(
                        Errno::EINVAL,
                        "Unexpected parameter for --install-source=: {}",
                        arg()
                    )
                })?;
            }
            "variables" => {
                args.touch_variables = parse_tristate_argument_with_auto("--variables=", arg())?;
            }
            "no-variables" => args.touch_variables = Some(false),
            "random-seed" => args.install_random_seed = bool_arg()?,
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "graceful" => args.graceful = GracefulMode::Yes,
            "quiet" => args.quiet = true,
            "entry-token" => args.entry_token = parse_boot_entry_token_type(arg())?,
            "make-entry-directory" | "make-machine-id-directory" => {
                args.make_entry_directory = match arg() {
                    "auto" => None,
                    arg => Some(parse_boolean_argument(
                        "--make-entry-directory=",
                        Some(arg),
                    )?),
                };
            }
            "json" => match parse_json_argument(arg())? {
                Some(flags) => args.json_format_flags = flags,
                None => return Ok(None),
            },
            "all-architectures" => args.arch_all = true,
            "efi-boot-option-description" => {
                let flags = StringSafeFlags::ALLOW_BACKSLASHES
                    | StringSafeFlags::ALLOW_QUOTES
                    | StringSafeFlags::ALLOW_GLOBS;
                if !string_is_safe(arg(), flags) {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Invalid --efi-boot-option-description=: {}",
                        cescape(arg())
                    ));
                }
                if arg().len() > EFI_BOOT_OPTION_DESCRIPTION_MAX {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "--efi-boot-option-description= too long: {} > {EFI_BOOT_OPTION_DESCRIPTION_MAX}",
                        arg().len()
                    ));
                }
                args.efi_boot_option_description = text();
            }
            "efi-boot-option-description-with-device" => {
                args.efi_boot_option_description_with_device = bool_arg()?;
            }
            "dry-run" => args.dry_run = true,
            "secure-boot-auto-enroll" => args.secure_boot_auto_enroll = bool_arg()?,
            "private-key" => args.private_key = text(),
            "private-key-source" => {
                args.private_key_source = parse_openssl_key_source_argument(arg())?
            }
            "certificate" => args.certificate = text(),
            "certificate-source" => {
                args.certificate_source = parse_openssl_certificate_source_argument(arg())?;
            }
            "oldest" => args.oldest = bool_arg()?,
            "keep-free" => {
                args.keep_free = if arg().is_empty() {
                    KEEP_FREE_BYTES_DEFAULT
                } else {
                    parse_size(arg(), 1024).map_err(|e| {
                        log_error_errno_field!(e, "Failed to parse --keep-free=: {}", arg())
                    })?
                };
            }
            "entry-title" => {
                if !arg().is_empty() && !efi_loader_entry_title_valid(arg()) {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Not a valid boot menu entry title: {}",
                        arg()
                    ));
                }
                args.entry_title = text().filter(|t| !t.is_empty());
            }
            "entry-version" => {
                if !arg().is_empty() && !version_is_valid(arg(), VersionFlags::empty()) {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Not a valid boot menu entry version: {}",
                        arg()
                    ));
                }
                args.entry_version = text().filter(|v| !v.is_empty());
            }
            "entry-commit" => {
                args.entry_commit = if arg().is_empty() {
                    0
                } else {
                    let n = safe_atou64(arg()).map_err(|e| {
                        log_error_errno_field!(
                            e,
                            "Failed to parse --entry-commit= parameter: {}",
                            arg()
                        )
                    })?;
                    if !entry_commit_valid(n) {
                        return Err(log_error_synthetic!(
                            Errno::EINVAL,
                            "Not a valid entry commit number."
                        ));
                    }
                    n
                };
            }
            "extra" => parse_extra(args, arg())?,
            "tries-left" => {
                args.tries_left = if arg().is_empty() {
                    None
                } else {
                    let u = safe_atou(arg()).map_err(|e| {
                        log_error_errno_field!(e, "Failed to parse tries left counter: {}", arg())
                    })?;
                    if u == u32::MAX {
                        return Err(log_error_synthetic!(
                            Errno::EINVAL,
                            "Tries left counter too large, refusing: {u}"
                        ));
                    }
                    Some(u)
                };
            }
            "introspect-cli" => return CLI.introspect_cli(args.json_format_flags).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }

    let verb_args = opts.args();
    let verb_is = |l: &[&str]| verb_args.first().is_none_or(|v| l.contains(&v.as_str()));
    let invalid = |message: &str| Err(log_error_synthetic!(Errno::EINVAL, "{message}"));

    let prints = [
        args.print_esp_path,
        args.print_dollar_boot_path,
        args.print_root_device > 0,
        args.print_loader_path,
        args.print_stub_path,
        args.print_efi_architecture,
    ];
    if prints.into_iter().filter(|p| *p).count() > 1 {
        return invalid(
            "--print-esp-path/-p, --print-boot-path/-x, --print-root-device=/-R, --print-loader-path, \
             --print-stub-path, --print-efi-architecture cannot be combined.",
        );
    }
    let offline = [
        "status",
        "list",
        "install",
        "update",
        "remove",
        "is-installed",
        "random-seed",
        "unlink",
        "cleanup",
    ];
    if (args.root.is_some() || args.image.is_some()) && !verb_is(&offline) {
        return invalid(&format!(
            "Options --root= and --image= are not supported with verb {}.",
            verb_args[0]
        ));
    }
    if args.root.is_some() && args.image.is_some() {
        return invalid(
            "Please specify either --root= or --image=, the combination of both is not supported.",
        );
    }
    if args.install_source != InstallSource::Auto && args.root.is_none() && args.image.is_none() {
        return invalid("--install-from-host is only supported with --root= or --image=.");
    }
    if args.dry_run && !verb_is(&["unlink", "cleanup"]) {
        return invalid("--dry-run is only supported with --unlink or --cleanup");
    }
    if args.secure_boot_auto_enroll {
        if args.certificate.is_none() {
            return invalid("Secure boot auto-enrollment requested but no certificate provided.");
        }
        if args.private_key.is_none() {
            return invalid("Secure boot auto-enrollment requested but no private key provided.");
        }
    }

    if sd_varlink::invocation(InvocationFlags::ALLOW_ACCEPT)
        .map_err(|e| log_error_errno!(e, "Failed to check if invoked in Varlink mode"))?
    {
        args.varlink = true;
        args.pager_flags |= PagerFlags::DISABLE;
    }
    Ok(Some(verb_args))
}

fn vl_server(args: &mut Args) -> Result<i32> {
    let server: Server<Args> = varlink_server_new(
        ServerFlags::ROOT_ONLY | ServerFlags::MYSELF_ONLY | ServerFlags::ALLOW_FD_PASSING_INPUT,
    );
    server
        .add_interface_many(&[
            &VL_INTERFACE_IO_SYSTEMD_BOOT_CONTROL,
            &VL_INTERFACE_IO_SYSTEMD_SYS_UPDATE_NOTIFY,
        ])
        .map_err(|e| log_error_errno!(e, "Failed to add Varlink interfaces"))?;
    server
        .bind_method_many(&[
            (
                "io.systemd.BootControl.ListBootEntries",
                vl_method_list_boot_entries,
            ),
            (
                "io.systemd.BootControl.SetRebootToFirmware",
                vl_method_set_reboot_to_firmware,
            ),
            (
                "io.systemd.BootControl.GetRebootToFirmware",
                vl_method_get_reboot_to_firmware,
            ),
            ("io.systemd.BootControl.Install", vl_method_install),
            ("io.systemd.BootControl.Link", vl_method_link),
            ("io.systemd.BootControl.LinkAuto", vl_method_link_auto),
            ("io.systemd.BootControl.Unlink", vl_method_unlink),
            (
                "io.systemd.SysUpdate.Notify.OnCompletedUpdate",
                vl_method_on_completed_update,
            ),
        ])
        .map_err(|e| log_error_errno!(e, "Failed to bind Varlink methods"))?;
    server
        .loop_auto(args)
        .map_err(|e| log_error_errno!(e, "Failed to run Varlink event loop"))?;
    Ok(0)
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    let mut args = Args::default();
    let Some(verb_args) = parse_argv(argv, &mut args)? else {
        return Ok(0);
    };
    if args.varlink {
        return vl_server(&mut args);
    }
    if args.print_root_device > 0 {
        return print_root_device(&args);
    }
    if args.print_loader_path || args.print_stub_path {
        return print_loader_or_stub_path(&mut args);
    }
    if args.print_efi_architecture {
        println!("{}", get_efi_arch());
        return Ok(0);
    }

    let Some(image) = &args.image else {
        return CLI.dispatch_verb(&verb_args, &mut args);
    };
    use DissectImageFlags as F;
    let flags = F::GENERIC_ROOT | F::USR_NO_ROOT | F::RELAX_VAR_CHECK | F::ALLOW_USERSPACE_VERITY;
    let (mounted_dir, _, _loop_device) =
        mount_image_privately_interactively(image, args.image_policy.as_ref(), flags)?;
    args.root = Some(mounted_dir.clone());
    let r = CLI.dispatch_verb(&verb_args, &mut args);
    let _ = umount_recursive(&mounted_dir, MntFlags::empty());
    r
}

fn main() -> ExitCode {
    main_function_with_positive_failure(run)
}
