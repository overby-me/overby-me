//! systemd-pull: `src/import/pull.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libarchive.so.13", "libbz2.so.1", "libcrypto.so.4", "liblz4.so.1", "liblzma.so.5", "libselinux.so.1", "libz.so.1", "libzstd.so.1";
    suggested: "libcurl.so.4";
}

mod pull_common;
mod pull_job;
mod pull_oci;
mod pull_raw;
mod pull_tar;

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::env_util::getenv_bool;
use sd_basic::hexdecoct::unhexmem;
use sd_basic::os_util::{ImageClass, image_name_is_valid};
use sd_basic::parse_util::{parse_boolean, parse_size, safe_atou64};
use sd_basic::path_util::{path_extract_filename, path_is_absolute, path_is_valid, path_join};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::signal_util::ignore_signals;
use sd_basic::string_util::empty_or_dash;
use sd_basic::web_util::{file_url_is_valid, http_url_is_valid};
use sd_basic::{
    Errno, Result, log_debug, log_error_errno, log_full_errno_field, log_info, log_warning_errno,
};
use sd_daemon_shared::daemon::{Daemon, event_loop};
use sd_machine_shared::discover_image::{image_find, image_root_pick};
use sd_shared::curl_util::{CurlGlue, HasCurl, curl_glue_new};
use sd_shared::import_util::{
    ImportVerify, import_url_last_component, raw_strip_suffixes, tar_strip_suffixes,
};
use sd_shared::libarchive_util::setlocale_from_environment;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, SYSTEM, USER, VERSION, option_long};
use sd_shared::parse_argument::{parse_boolean_argument, parse_path_argument};
use sd_shared::verbs::{Cli, CommandDescription, Item, VERB_ANY, VerbFlags, command, verb};
use sd_varlink::json::FormatFlags;
use systemd_import::import_common::{ImportFlags, import_allocate_event_with_signals};
use systemd_import::oci_util::oci_ref_parse;

use pull_job::Jobs;
use pull_oci::{OciPull, oci_pull_start, oci_pull_unref};
use pull_raw::{RawPull, RawPullArguments, raw_pull_start, raw_pull_unref};
use pull_tar::{TarPull, tar_pull_start, tar_pull_unref};

/// The state behind the event loop: the jobs, and the pull they belong to, which is one of the three.
pub struct Manager {
    daemon: Daemon<Self>,
    glue: Option<CurlGlue<Self>>,
    jobs: Jobs,
    raw: RawPull,
    tar: TarPull,
    oci: OciPull,
}

sd_daemon_shared::application!(Manager, daemon);

impl HasCurl for Manager {
    fn exiting(&mut self) -> bool {
        self.daemon.exit_code().is_some()
    }
}

impl Manager {
    fn on_finished(&mut self, r: Result) {
        if r.is_ok() {
            log_info!("Operation completed successfully.");
        }
        self.daemon.exit(r.err().map_or(0, |e| e as i32));
    }
}

struct Args {
    image_root: String,
    /// None if there is a literal checksum.
    verify: Option<ImportVerify>,
    import_flags: ImportFlags,
    offset: u64,
    size_max: u64,
    checksum: Vec<u8>,
    class: ImageClass,
    runtime_scope: Option<RuntimeScope>,
}

const AUXILIARY_FLAGS: ImportFlags = ImportFlags::PULL_SETTINGS
    .union(ImportFlags::PULL_ROOTHASH)
    .union(ImportFlags::PULL_ROOTHASH_SIGNATURE)
    .union(ImportFlags::PULL_VERITY);

const ITEMS: &[Item<Args>] = &[
    command(CommandDescription {
        names: &["systemd-pull"],
        abstract_: "Download disk images.",
        ..CommandDescription::EMPTY
    }),
    verb(
        verb_tar,
        "tar",
        &["URL [NAME]"],
        2,
        3,
        VerbFlags::empty(),
        "Download a TAR image",
    ),
    verb(
        verb_raw,
        "raw",
        &["URL [NAME]"],
        2,
        3,
        VerbFlags::empty(),
        "Download a RAW image",
    ),
    verb(
        verb_oci,
        "oci",
        &["REF [NAME]"],
        2,
        3,
        VerbFlags::empty(),
        "Download an OCI image",
    ),
    verb(
        verb_help,
        "help",
        &[],
        VERB_ANY,
        VERB_ANY,
        VerbFlags::empty(),
        "",
    ),
];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option_long("force", "", "Force creation of image"),
    option_long("image-root", "PATH", "Image root directory"),
    option_long(
        "verify",
        "MODE",
        "Verify downloaded image, one of: 'no', 'checksum', 'signature' or literal SHA256 hash",
    ),
    option_long("settings", "BOOL", "Download settings file with image"),
    option_long("roothash", "BOOL", "Download root hash file with image"),
    option_long(
        "roothash-signature",
        "BOOL",
        "Download root hash signature file with image",
    ),
    option_long("verity", "BOOL", "Download verity file with image"),
    option_long("read-only", "", "Create a read-only image"),
    option_long("direct", "", "Download directly to specified file"),
    option_long(
        "btrfs-subvol",
        "BOOL",
        "Controls whether to create a btrfs subvolume instead of a directory",
    ),
    option_long(
        "btrfs-quota",
        "BOOL",
        "Controls whether to set up quota for btrfs subvolume",
    ),
    option_long(
        "convert-qcow2",
        "BOOL",
        "Controls whether to convert QCOW2 images to regular disk images",
    ),
    option_long(
        "sync",
        "BOOL",
        "Controls whether to sync() before completing",
    ),
    option_long(
        "zero-fill",
        "BOOL",
        "Controls whether to fill up the destination range with zeroes",
    ),
    option_long("offset", "BYTES", "Offset to seek to in destination"),
    option_long(
        "size-max",
        "BYTES",
        "Maximum number of bytes to write to destination",
    ),
    option_long(
        "class",
        "CLASS",
        "Select image class (machine, sysext, confext, portable)",
    ),
    option_long(
        "keep-download",
        "BOOL",
        "Keep a pristine copy of the downloaded file around",
    ),
    SYSTEM,
    USER,
    INTROSPECT_CLI,
];

static CLI: Cli<Args> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

fn verb_help(_: &[String], _: usize, _: &mut Args) -> Result<i32> {
    CLI.command_print_help(None)
}

/// Checks the name of the image, or the path to write to, and says what we are going to do.
fn normalize_local(args: &Args, local: Option<&str>, url: &str) -> Result<Option<String>> {
    let flags = args.import_flags;
    let mut ll = None;

    if flags.contains(ImportFlags::DIRECT) {
        match local {
            None => log_debug!("Writing downloaded data to STDOUT."),
            Some(local) => {
                let path = if path_is_absolute(local) {
                    local.into()
                } else {
                    path_join(&[&args.image_root, local])
                };
                if !path_is_valid(&path) {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Local path name '{path}' is not valid."
                    ));
                }
                ll = Some(path);
            }
        }
    } else if let Some(local) = local {
        if !image_name_is_valid(local) {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Local image name '{local}' is not valid."
            ));
        }
        if !flags.contains(ImportFlags::FORCE) {
            match image_find(args.runtime_scope, args.class, local, None) {
                Err(Errno::ENOENT) => (),
                Err(e) => {
                    return Err(log_error_errno!(
                        e,
                        "Failed to check whether image '{local}' exists"
                    ));
                }
                Ok(_) => {
                    return Err(log_error_synthetic!(
                        Errno::EEXIST,
                        "Image '{local}' already exists."
                    ));
                }
            }
        }
        ll = Some(local.into());
    }

    match &ll {
        Some(ll) if args.offset != u64::MAX => log_info!(
            "Pulling '{url}', saving at offset {} in '{ll}'.",
            args.offset
        ),
        Some(ll) => log_info!("Pulling '{url}', saving as '{ll}'."),
        None => log_info!("Pulling '{url}'."),
    }
    if !flags.contains(ImportFlags::DIRECT) {
        log_info!("Operating on image directory '{}'.", args.image_root);
    }
    if !flags.contains(ImportFlags::SYNC) {
        log_info!("File system synchronization on completion is off.");
    }
    Ok(ll)
}

/// Runs one pull until it is over, successful or not, and cleans up behind it.
fn pull(
    image_root: &str,
    start: impl FnOnce(&mut Manager) -> Result,
    unref: fn(&mut Manager),
) -> Result<i32> {
    let mut m = Manager {
        daemon: import_allocate_event_with_signals()?,
        glue: None,
        jobs: Jobs::default(),
        raw: RawPull::new(image_root),
        tar: TarPull::new(image_root),
        oci: OciPull::new(image_root),
    };
    let glue =
        curl_glue_new(&mut m).map_err(|e| log_error_errno!(e, "Failed to allocate puller"))?;
    m.glue = Some(glue);

    let r = start(&mut m)
        .map_err(|e| log_error_errno!(e, "Failed to pull image"))
        .and_then(|()| {
            event_loop(&mut m).map_err(|e| log_error_errno!(e, "Failed to run event loop"))
        })
        .inspect(|_| log_info!("Exiting."));
    unref(&mut m);
    match r? {
        0 => Ok(0),
        e => Err(Errno::from_raw(e)),
    }
}

fn check_url(url: &str) -> Result {
    if http_url_is_valid(url) || file_url_is_valid(url) {
        return Ok(());
    }
    Err(log_error_synthetic!(
        Errno::EINVAL,
        "URL '{url}' is not valid."
    ))
}

/// The name of the image, by default what `strip_suffixes` makes of the name in the URL.
fn find_local(
    argv: &[String],
    url: &str,
    strip_suffixes: fn(&str) -> Result<String>,
) -> Result<Option<String>> {
    match argv.get(2) {
        Some(local) => Ok(Some(local.clone()).filter(|l| !empty_or_dash(l))),
        None => {
            let l = import_url_last_component(url)
                .map_err(|e| log_error_errno!(e, "Failed to get final component of URL"))?;
            strip_suffixes(&l).map(Some)
        }
    }
}

fn verb_tar(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let url = argv[1].as_str();
    check_url(url)?;
    let local = find_local(argv, url, |name| {
        // Upstream takes every error for this one.
        tar_strip_suffixes(name).map_err(|e| {
            sd_basic::log_error!("Out of memory.");
            match e {
                Errno::ENOMEM => e,
                _ => Errno::ENOMEM,
            }
        })
    })?;

    if local.is_none() && args.import_flags.contains(ImportFlags::DIRECT) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Pulling tar images to STDOUT is not supported."
        ));
    }

    let normalized = normalize_local(args, local.as_deref(), url)?;
    pull(
        &args.image_root,
        |m| {
            tar_pull_start(
                m,
                url,
                normalized.as_deref(),
                args.import_flags & ImportFlags::PULL_FLAGS_MASK_TAR,
                args.verify,
                &args.checksum,
            )
        },
        tar_pull_unref,
    )
}

fn verb_raw(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let url = argv[1].as_str();
    check_url(url)?;
    let local = find_local(argv, url, |name| Ok(raw_strip_suffixes(name)))?;
    let normalized = normalize_local(args, local.as_deref(), url)?;
    pull(
        &args.image_root,
        |m| {
            raw_pull_start(
                m,
                &RawPullArguments {
                    url,
                    local: normalized.as_deref(),
                    offset: args.offset,
                    size_max: args.size_max,
                    flags: args.import_flags & ImportFlags::PULL_FLAGS_MASK_RAW,
                    verify: args.verify,
                    checksum: &args.checksum,
                },
            )
        },
        raw_pull_unref,
    )
}

fn verb_oci(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let ref_ = argv[1].as_str();
    let image = oci_ref_parse(ref_)
        .map_err(|e| match e {
            Errno::EINVAL => {
                log_full_errno_field!(sd_basic::log::LOG_ERR, e, "OCI ref '{ref_}' is invalid.")
            }
            _ => log_error_errno!(e, "Failed to check of OCI ref '{ref_}' is valid"),
        })?
        .image;

    let local = match argv.get(2) {
        Some(local) => Some(local.clone()).filter(|l| !empty_or_dash(l)),
        None => Some(path_extract_filename(&image).map_err(|e| {
            log_error_errno!(e, "Failed to get extract final component of '{image}'")
        })?),
    };

    let normalized = normalize_local(args, local.as_deref(), ref_)?;
    pull(
        &args.image_root,
        |m| {
            oci_pull_start(
                m,
                ref_,
                normalized.as_deref(),
                args.import_flags & ImportFlags::PULL_FLAGS_MASK_OCI,
            )
        },
        oci_pull_unref,
    )
}

fn parse_verify(args: &mut Args, s: &str) -> Result {
    if let Some(v) = ImportVerify::from_string(s) {
        args.verify = Some(v);
        return Ok(());
    }

    let h = unhexmem(s).unwrap_or_default();
    if h.is_empty() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Invalid verification setting: {s}"
        ));
    }
    if h.len() != 32 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "64 hex character SHA256 hash required when specifying explicit checksum, {} specified",
            h.len() * 2
        ));
    }
    args.checksum = h;
    args.import_flags.remove(AUXILIARY_FLAGS);
    args.verify = None;
    Ok(())
}

/// `FILE_SIZE_VALID()`: the kernel has signed offsets.
fn file_size_valid(size: u64) -> bool {
    size >> 63 == 0
}

/// `parsed` is what became of the argument of `--name=`.
fn check_size(name: &str, arg: &str, parsed: Result<u64>) -> Result<u64> {
    let u = parsed.map_err(|e| {
        log_full_errno_field!(
            sd_basic::log::LOG_ERR,
            e,
            "Failed to parse --{name}= argument: {arg}"
        )
    })?;
    if !file_size_valid(u) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Argument to --{name}= switch too large: {arg}"
        ));
    }
    Ok(u)
}

/// What the options mean together.
fn finalize_arguments(
    args: &mut Args,
    image_root: Option<String>,
    auto_settings: bool,
    auto_keep_download: bool,
) -> Result {
    let has_offset = args.offset != u64::MAX;
    let has_size = args.size_max != u64::MAX;
    let refuse = |message: &str| Err(log_error_synthetic!(Errno::EINVAL, "{message}"));

    if has_offset
        && has_size
        && !args
            .offset
            .checked_add(args.size_max)
            .is_some_and(file_size_valid)
    {
        return refuse("File offset und maximum size out of range.");
    }
    if has_offset && !args.import_flags.contains(ImportFlags::DIRECT) {
        return refuse("File offset only supported in --direct mode.");
    }
    if args.import_flags.contains(ImportFlags::ZERO_FILL) && !(has_offset && has_size) {
        return refuse(
            "Zero filling only supported if both --offset= and --size-max= are specified.",
        );
    }
    if !args.checksum.is_empty() && args.import_flags.intersects(AUXILIARY_FLAGS) {
        return refuse(
            "Literal checksum verification only supported if no associated files are downloaded.",
        );
    }

    args.image_root = match image_root {
        Some(root) => root,
        None => image_root_pick(
            args.runtime_scope.unwrap_or(RuntimeScope::System),
            args.class,
            false,
        )
        .map_err(|e| log_error_errno!(e, "Failed to pick image root"))?,
    };

    // Other images have no use for .nspawn files.
    if auto_settings && args.class != ImageClass::Machine {
        args.import_flags.remove(ImportFlags::PULL_SETTINGS);
    }

    // Other images are not modified while they are in use, so there is no need for an original.
    if auto_keep_download {
        args.import_flags.set(
            ImportFlags::PULL_KEEP_DOWNLOAD,
            args.class == ImageClass::Machine,
        );
    }

    if args.runtime_scope == Some(RuntimeScope::User) {
        args.import_flags |= ImportFlags::FOREIGN_UID;
    }
    Ok(())
}

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>, args: &mut Args) -> Result<Option<Vec<String>>> {
    let mut auto_settings = true;
    let mut auto_keep_download = true;
    let mut image_root = None;

    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "force" => args.import_flags |= ImportFlags::FORCE,
            "image-root" => image_root = parse_path_argument(opts.arg(), false)?,
            "verify" => parse_verify(args, opts.arg())?,
            "settings" => {
                let b = parse_boolean_argument("--settings=", Some(opts.arg()))?;
                args.import_flags.set(ImportFlags::PULL_SETTINGS, b);
                auto_settings = false;
            }
            "roothash" => {
                let b = parse_boolean_argument("--roothash=", Some(opts.arg()))?;
                args.import_flags.set(ImportFlags::PULL_ROOTHASH, b);
                // Without the hash its signature is of no use.
                if !b {
                    args.import_flags
                        .remove(ImportFlags::PULL_ROOTHASH_SIGNATURE);
                }
            }
            "read-only" => args.import_flags |= ImportFlags::READ_ONLY,
            "direct" => {
                args.import_flags |= ImportFlags::DIRECT;
                args.import_flags.remove(AUXILIARY_FLAGS);
            }
            "roothash-signature" | "verity" | "btrfs-subvol" | "btrfs-quota" | "convert-qcow2"
            | "sync" | "zero-fill" => {
                let b = parse_boolean_argument(&format!("--{c}="), Some(opts.arg()))?;
                let flag = match c {
                    "roothash-signature" => ImportFlags::PULL_ROOTHASH_SIGNATURE,
                    "verity" => ImportFlags::PULL_VERITY,
                    "btrfs-subvol" => ImportFlags::BTRFS_SUBVOL,
                    "btrfs-quota" => ImportFlags::BTRFS_QUOTA,
                    "convert-qcow2" => ImportFlags::CONVERT_QCOW2,
                    "sync" => ImportFlags::SYNC,
                    _ => ImportFlags::ZERO_FILL,
                };
                args.import_flags.set(flag, b);
            }
            "offset" => args.offset = check_size(c, opts.arg(), safe_atou64(opts.arg()))?,
            "size-max" => args.size_max = check_size(c, opts.arg(), parse_size(opts.arg(), 1024))?,
            "class" => {
                args.class = ImageClass::from_string(opts.arg()).ok_or_else(|| {
                    log_error_synthetic!(
                        Errno::EINVAL,
                        "Failed to parse --class= argument: {}",
                        opts.arg()
                    )
                })?;
            }
            "keep-download" => {
                let b = parse_boolean(opts.arg()).map_err(|e| {
                    log_full_errno_field!(
                        sd_basic::log::LOG_ERR,
                        e,
                        "Failed to parse --keep-download= argument: {}",
                        opts.arg()
                    )
                })?;
                args.import_flags.set(ImportFlags::PULL_KEEP_DOWNLOAD, b);
                auto_keep_download = false;
            }
            "system" => args.runtime_scope = Some(RuntimeScope::System),
            "user" => args.runtime_scope = Some(RuntimeScope::User),
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }

    finalize_arguments(args, image_root, auto_settings, auto_keep_download)?;
    Ok(Some(opts.args()))
}

/// So that these settings of a low level can be changed for systemd-importd.service.
fn parse_env(flags: &mut ImportFlags) {
    for (name, flag) in [
        ("SYSTEMD_IMPORT_BTRFS_SUBVOL", ImportFlags::BTRFS_SUBVOL),
        ("SYSTEMD_IMPORT_BTRFS_QUOTA", ImportFlags::BTRFS_QUOTA),
        ("SYSTEMD_IMPORT_SYNC", ImportFlags::SYNC),
    ] {
        match getenv_bool(name) {
            Ok(b) => flags.set(flag, b),
            Err(Errno::ENXIO) => (),
            Err(e) => drop(log_warning_errno!(e, "Failed to parse ${name}")),
        }
    }
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    setlocale_from_environment();
    log_setup();

    let mut args = Args {
        image_root: String::new(),
        verify: Some(ImportVerify::Signature),
        import_flags: AUXILIARY_FLAGS
            | ImportFlags::BTRFS_SUBVOL
            | ImportFlags::BTRFS_QUOTA
            | ImportFlags::CONVERT_QCOW2
            | ImportFlags::SYNC,
        offset: u64::MAX,
        size_max: u64::MAX,
        checksum: Vec::new(),
        class: ImageClass::Machine,
        runtime_scope: None,
    };
    parse_env(&mut args.import_flags);

    let Some(verb_args) = parse_argv(argv, &mut args)? else {
        return Ok(0);
    };

    let _ = ignore_signals(&[libc::SIGPIPE]);

    CLI.dispatch_verb(&verb_args, &mut args)
}

fn main() -> ExitCode {
    main_function(run)
}
