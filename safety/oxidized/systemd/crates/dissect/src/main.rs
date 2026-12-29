//! systemd-dissect, and as `mount.ddi` a helper of mount(8): `src/dissect/dissect.c`

#[macro_use(print, println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libarchive.so.13", "libselinux.so.1";
    suggested: "libcrypto.so.4", "libcryptsetup.so.12";
}

mod actions;
mod dissect;
mod files;

use std::ffi::OsString;
use std::os::fd::{AsFd, OwnedFd};
use std::process::ExitCode;
use std::rc::Rc;

use nix::fcntl::OFlag;
use sd_basic::capability_util::{CAP_CHOWN, CAP_SYS_ADMIN, have_effective_cap};
use sd_basic::env_util::{getenv_bool, getenv_steal_erase};
use sd_basic::errno::errno_is_privilege;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fileio::read_full_file;
use sd_basic::hexdecoct::{unbase64mem, unhexmem};
use sd_basic::image_policy::{ImagePolicy, parse_image_policy_argument};
use sd_basic::log::LOG_ERR;
use sd_basic::memory_util::explicit_bzero_safe;
use sd_basic::parse_util::parse_boolean;
use sd_basic::path_util::{path_extract_filename, path_startswith};
use sd_basic::process_util::must_be_root;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::terminal_util::isatty_safe;
use sd_basic::uid_classification::{FOREIGN_UID_BASE, uid_is_container, uid_is_foreign};
use sd_basic::user_util::{UID_INVALID, parse_uid};
use sd_basic::vpick::{
    PICK_FILTER_IMAGE_DIR, PICK_FILTER_IMAGE_RAW, PickFilter, PickFlags, path_pick_update_warn,
};
use sd_basic::{
    Errno, Result, gpt::PartitionDesignator, log_debug, log_debug_errno, log_error_errno,
    log_error_errno_field, log_warning_errno,
};
use sd_device::Device;
use sd_dissect::dissect_image::{
    DissectImageFlags, DissectedImage, ImageFilter, VeritySettings, dissect_loop_device_and_warn,
    dissected_image_decrypt_interactively, dissected_image_guess_verity_roothash,
    dissected_image_load_verity_sig_partition, image_filter_parse, mountfsd_mount_image,
    verity_settings_load,
};
use sd_dissect::loop_util::{
    LO_FLAGS_PARTSCAN, LOOP_DEVICE_MAY_POPULATE_PARTITION_TABLE, LoopDevice,
    loop_device_make_by_path, loop_device_make_by_path_memory, loop_device_set_filename,
};
use sd_dissect::nsresource::{NSRESOURCE_UIDS_64K, nsresource_allocate_userns};
use sd_shared::libarchive_util::dlopen_libarchive;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{
    HELP, INTROSPECT_CLI, JSON, NO_LEGEND, NO_PAGER, Opt, OptionFlags, VERSION, option,
    option_group, option_long, option_namespace, option_short,
};
use sd_shared::pager::PagerFlags;
use sd_shared::parse_argument::{
    parse_boolean_argument, parse_json_argument, parse_path_argument,
    parse_tristate_argument_with_auto,
};
use sd_shared::verbs::{Cli, CommandDescription, command, invoked_as};
use sd_varlink::json::FormatFlags;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Dissect,
    Mount,
    Umount,
    Attach,
    Detach,
    List,
    Mtree,
    With,
    CopyFrom,
    CopyTo,
    Discover,
    Validate,
    MakeArchive,
    Shift,
}

pub struct Args {
    action: Action,
    image: Option<String>,
    /// In place of an image, for the actions that also take a directory
    root: Option<String>,
    path: Option<String>,
    source: String,
    /// `None` for standard output
    target: Option<String>,
    flags: DissectImageFlags,
    verity_settings: VeritySettings,
    json_format_flags: FormatFlags,
    pager_flags: PagerFlags,
    legend: bool,
    rmdir: bool,
    in_memory: bool,
    argv: Vec<String>,
    loop_ref: Option<String>,
    loop_ref_auto: bool,
    image_policy: Option<ImagePolicy>,
    mtree_hash: bool,
    via_service: bool,
    /// `None` for both
    runtime_scope: Option<RuntimeScope>,
    all: bool,
    uid_base: libc::uid_t,
    quiet: bool,
    image_filter: Option<ImageFilter>,
    /// `None`: for directories, but not for files
    copy_ownership: Option<bool>,
}

impl Default for Args {
    fn default() -> Self {
        use DissectImageFlags as F;
        Self {
            action: Action::Dissect,
            image: None,
            root: None,
            path: None,
            source: String::new(),
            target: None,
            flags: F::GENERIC_ROOT
                | F::DISCARD_ON_LOOP
                | F::RELAX_VAR_CHECK
                | F::FSCK
                | F::USR_NO_ROOT
                | F::GROWFS
                | F::PIN_PARTITION_DEVICES
                | F::ADD_PARTITION_DEVICES
                | F::ALLOW_USERSPACE_VERITY,
            verity_settings: VeritySettings::default(),
            json_format_flags: FormatFlags::OFF,
            pager_flags: PagerFlags::empty(),
            legend: true,
            rmdir: false,
            in_memory: false,
            argv: Vec::new(),
            loop_ref: None,
            loop_ref_auto: false,
            image_policy: None,
            mtree_hash: true,
            via_service: false,
            runtime_scope: None,
            all: false,
            uid_base: UID_INVALID,
            quiet: false,
            image_filter: None,
            copy_ownership: None,
        }
    }
}

const NAMESPACE_DISSECT: &str = "systemd-dissect";
const NAMESPACE_MOUNT: &str = "mount.ddi";

const OPTIONS: &[Opt] = &[
    option_namespace(NAMESPACE_DISSECT),
    NO_PAGER,
    NO_LEGEND,
    option_long(
        "mkdir",
        "",
        "Make mount directory before mounting, if missing",
    ),
    option_long("rmdir", "", "Remove mount directory after unmounting"),
    option("r", "read-only", "", "Mount read-only"),
    option_long(
        "discard",
        "MODE",
        "Choose discard mode (disabled, loop, all, crypto)",
    ),
    option_long("in-memory", "", "Copy image into memory"),
    option_long("root-hash", "HASH", "Specify root hash for verity"),
    option_long("usr-hash", "HASH", "Same, but for the usr partition"),
    option_long(
        "root-hash-sig",
        "SIG",
        "Specify signature of root hash for verity as DER-encoded PKCS7, either as a path to a file or as an ASCII \
         base64-encoded string prefixed by 'base64:'",
    ),
    option_long("usr-hash-sig", "SIG", "Same, but for the usr partition"),
    option_long(
        "verity-data",
        "PATH",
        "Specify data file with hash tree for verity if it is not embedded in IMAGE",
    ),
    option_long("fsck", "BOOL", "Run fsck before mounting"),
    option_long(
        "growfs",
        "BOOL",
        "Grow file system to partition size, if marked",
    ),
    JSON,
    option_long(
        "loop-ref",
        "NAME",
        "Set reference string for loopback device",
    ),
    option_long(
        "loop-ref-auto",
        "",
        "Derive reference string from image file name",
    ),
    option_long("image-policy", "POLICY", "Specify image dissection policy"),
    option_long(
        "mtree-hash",
        "BOOL",
        "Whether to include SHA256 hash in the mtree output",
    ),
    option_long("system", "", "Discover system images"),
    option_long("user", "", "Discover user images"),
    option_long("all", "", "Show hidden images too"),
    option(
        "q",
        "quiet",
        "",
        "Suppress output of chosen loopback block device",
    ),
    option_long("image-filter", "FILTER", "Specify image dissection filter"),
    option_long(
        "copy-ownership",
        "BOOL",
        "Whether to copy ownership when copying files",
    ),
    option_group("Commands"),
    HELP,
    VERSION,
    option(
        "m",
        "mount",
        "",
        "Mount the image to the specified directory",
    ),
    option_short("M", "", "Shortcut for --mount --mkdir"),
    option(
        "u",
        "umount",
        "",
        "Unmount the image from the specified directory",
    ),
    option_short("U", "", "Shortcut for --umount --rmdir"),
    option_long(
        "attach",
        "",
        "Attach the disk image to a loopback block device",
    ),
    option_long("detach", "", "Detach a loopback block device again"),
    option(
        "l",
        "list",
        "",
        "List all the files and directories of the specified OS image",
    ),
    option_long("mtree", "", "Show BSD mtree manifest of OS image"),
    option_long("with", "", "Mount, run command, unmount").flags(OptionFlags::STOPS_PARSING),
    option("x", "copy-from", "", "Copy files from image to host"),
    option("a", "copy-to", "", "Copy files from host to image"),
    option_long("make-archive", "", "Convert the DDI to an archive file"),
    option_long("discover", "", "Discover DDIs in well known directories"),
    option_long("validate", "", "Validate image and image policy"),
    option_long("shift", "", "Shift UID range to selected base"),
    INTROSPECT_CLI,
    option_namespace(NAMESPACE_MOUNT),
    option_short("f", "", ""),
    option_short("o", "OPTIONS", ""),
    option_short("t", "FSTYPE", ""),
    option_short("s", "", ""),
    option_short("n", "", ""),
    option_short("v", "", ""),
    option_short("N", "NS", ""),
];

static CLI: Cli<Args> = Cli {
    items: &[
        command(CommandDescription {
            names: &["systemd-dissect"],
            abstract_: "Dissect a Discoverable Disk Image (DDI).",
            argspec: &[
                "IMAGE",
                "--mount IMAGE PATH",
                "--umount PATH",
                "--attach IMAGE",
                "--detach PATH",
                "--list IMAGE",
                "--mtree IMAGE",
                "--with IMAGE [COMMAND…]",
                "--copy-from IMAGE PATH [TARGET]",
                "--copy-to IMAGE [SOURCE] PATH",
                "--make-archive IMAGE [TARGET]",
                "--discover",
                "--validate IMAGE",
                "--shift IMAGE UIDBASE",
            ],
            man_pages: &["systemd-dissect(1)"],
            option_namespace: Some(NAMESPACE_DISSECT),
            ..CommandDescription::EMPTY
        }),
        command(CommandDescription {
            names: &["mount.ddi"],
            abstract_: "External helper for mount.8 to mount Discoverable Disk Images (DDIs).",
            man_pages: &["systemd-dissect(1)"],
            option_namespace: Some(NAMESPACE_MOUNT),
            ..CommandDescription::EMPTY
        }),
    ],
    options: OPTIONS,
};

enum ImagePath {
    Directory(String),
    Image(String),
}

fn image_path_argument(path: &str) -> Result<ImagePath> {
    let Some(mut p) = parse_path_argument(path, false)? else {
        return Err(log_error_errno!(Errno::EFAULT, "Failed to stat (null)"));
    };
    // From a unit that was instantiated by udev it is the path in sysfs.
    if path_startswith(&p, "/sys/").is_some() {
        let dev = Device::new_from_syspath(&p)
            .map_err(|e| log_error_errno!(e, "Failed to get device from syspath '{p}'"))?;
        p = dev
            .devname()
            .map_err(|e| log_error_errno!(e, "Failed to get devname for '{p}'"))?;
    }
    let st =
        nix::sys::stat::stat(p.as_str()).map_err(|e| log_error_errno!(e, "Failed to stat {p}"))?;
    Ok(if st.st_mode & libc::S_IFMT == libc::S_IFDIR {
        ImagePath::Directory(p)
    } else {
        ImagePath::Image(p)
    })
}

impl Args {
    fn set_image(&mut self, path: &str) -> Result {
        match image_path_argument(path)? {
            ImagePath::Image(p) => self.image = Some(p),
            ImagePath::Directory(p) => {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "{p} is not an image file."
                ));
            }
        }
        Ok(())
    }

    fn set_image_or_root(&mut self, path: &str) -> Result {
        match image_path_argument(path)? {
            ImagePath::Image(p) => self.image = Some(p),
            ImagePath::Directory(p) => self.root = Some(p),
        }
        Ok(())
    }

    /// Root hash and signature have to be for the same partition.
    fn set_verity_designator(&mut self, d: PartitionDesignator) -> Result {
        if self.verity_settings.designator.is_some_and(|x| x != d) {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Cannot combine --root-hash=/--root-hash-sig= and --usr-hash=/--usr-hash-sig= options."
            ));
        }
        self.verity_settings.designator = Some(d);
        Ok(())
    }

    fn parse_root_hash(&mut self, arg: &str, d: PartitionDesignator) -> Result {
        self.set_verity_designator(d)?;
        let hash =
            unhexmem(arg).map_err(|e| log_error_errno!(e, "Failed to parse root hash '{arg}'"))?;
        if hash.len() < 16 {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Root hash must be at least 128-bit long: {arg}"
            ));
        }
        self.verity_settings.root_hash = hash;
        Ok(())
    }

    fn parse_root_hash_sig(&mut self, arg: &str, d: PartitionDesignator) -> Result {
        self.set_verity_designator(d)?;
        self.verity_settings.root_hash_sig = match arg.strip_prefix("base64:") {
            Some(value) => unbase64mem(value)
                .map_err(|e| log_error_errno!(e, "Failed to parse root hash signature '{arg}'"))?,
            None => read_full_file(arg).map_err(|e| {
                log_error_errno!(e, "Failed to read root hash signature file '{arg}'")
            })?,
        };
        Ok(())
    }

    /// Returns false if the argument only asks for a list.
    fn parse_discard(&mut self, arg: &str) -> Result<bool> {
        use DissectImageFlags as F;
        let flags = match arg {
            "disabled" => F::empty(),
            "loop" => F::DISCARD_ON_LOOP,
            "all" => F::DISCARD_ON_LOOP | F::DISCARD,
            "crypt" => F::DISCARD_ANY,
            "list" => {
                println!("disabled\nall\ncrypt\nloop");
                return Ok(false);
            }
            _ => {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Unknown --discard= parameter: {arg}"
                ));
            }
        };
        self.flags = self.flags & !F::DISCARD_ANY | flags;
        Ok(true)
    }

    fn set_boolean_flag(&mut self, flag: DissectImageFlags, name: &str, arg: &str) -> Result {
        let b = parse_boolean(arg)
            .map_err(|e| log_error_errno_field!(e, "Failed to parse --{name}= parameter: {arg}"))?;
        self.flags.set(flag, b);
        Ok(())
    }

    /// What is left of the command line depends on the action.
    fn parse_positional(&mut self, args: &[String]) -> Result {
        use DissectImageFlags as F;
        let expect = |n: std::ops::RangeInclusive<usize>, what: &str| {
            if n.contains(&args.len()) {
                Ok(())
            } else {
                Err(log_error_synthetic!(Errno::EINVAL, "Expected {what}."))
            }
        };
        const IMAGE: &str = "an image file path as only argument";
        let path = |p: &str| parse_path_argument(p, false);

        match self.action {
            Action::Dissect => {
                expect(1..=1, IMAGE)?;
                self.set_image(&args[0])?;
                // Whatever is in there can be shown, even if it is nothing.
                self.flags |= F::READ_ONLY | F::ALLOW_EMPTY;
            }
            Action::Mount => {
                expect(
                    2..=2,
                    "an image file path and mount point path as only arguments",
                )?;
                self.set_image(&args[0])?;
                self.path = path(&args[1])?;
                self.flags |= F::REQUIRE_ROOT;
            }
            Action::Umount => {
                expect(1..=1, "a mount point path as only argument")?;
                self.path = path(&args[0])?;
            }
            Action::Attach => {
                expect(1..=1, IMAGE)?;
                self.set_image(&args[0])?;
            }
            Action::Detach => {
                expect(
                    1..=1,
                    "an image file path or loopback device as only argument",
                )?;
                self.set_image(&args[0])?;
            }
            Action::List | Action::Mtree => {
                expect(1..=1, "an image file or directory path as only argument")?;
                self.set_image_or_root(&args[0])?;
                self.flags |= F::READ_ONLY | F::REQUIRE_ROOT;
            }
            Action::MakeArchive => {
                expect(
                    1..=2,
                    "an image file, and an optional target path as only arguments",
                )?;
                self.set_image_or_root(&args[0])?;
                self.target = args
                    .get(1)
                    .filter(|t| !matches!(t.as_str(), "" | "-"))
                    .cloned();
                self.flags |= F::READ_ONLY | F::REQUIRE_ROOT;
            }
            Action::CopyFrom => {
                expect(
                    2..=3,
                    "an image file or directory path, a source path and an optional destination path as only arguments",
                )?;
                self.set_image_or_root(&args[0])?;
                self.source = args[1].clone();
                self.target = args.get(2).filter(|t| *t != "-").cloned();
                self.flags |= F::READ_ONLY | F::REQUIRE_ROOT;
            }
            Action::CopyTo => {
                expect(
                    2..=3,
                    "an image file or directory path, an optional source path and a destination path as only arguments",
                )?;
                self.set_image_or_root(&args[0])?;
                // Without a source it is standard input.
                (self.source, self.target) = match &args[1..] {
                    [source, target] => (source.clone(), Some(target.clone())),
                    rest => ("-".into(), rest.first().cloned()),
                };
                self.flags |= F::REQUIRE_ROOT;
            }
            Action::With => {
                expect(
                    1..=usize::MAX,
                    "an image file path and an optional command line",
                )?;
                self.set_image(&args[0])?;
                self.argv = args[1..].to_vec();
            }
            Action::Discover => expect(0..=0, "no argument")?,
            Action::Validate => {
                expect(1..=1, IMAGE)?;
                self.set_image(&args[0])?;
                self.flags |= F::READ_ONLY;
                self.flags &= !(F::PIN_PARTITION_DEVICES | F::ADD_PARTITION_DEVICES);
            }
            Action::Shift => {
                expect(2..=2, "an image path and a UID base as only argument")?;
                self.set_image_or_root(&args[0])?;
                self.uid_base = parse_uid_base(&args[1])?;
                self.flags |= F::REQUIRE_ROOT;
            }
        }
        Ok(())
    }

    fn check_privileges(&self) -> Result {
        let need = |cap, name: &str, what: &str| {
            if have_effective_cap(cap)
                .map_err(|e| log_error_errno!(e, "Failed to determine if we have {name}"))?
            {
                Ok(())
            } else {
                Err(log_error_synthetic!(
                    Errno::EPERM,
                    "Need to have {name} to {what}"
                ))
            }
        };
        match self.action {
            Action::Mount | Action::Umount => {
                need(CAP_SYS_ADMIN, "CAP_SYS_ADMIN", "mount/unmount images")
            }
            Action::Shift => need(CAP_CHOWN, "CAP_CHOWN", "shift UID ranges"),
            Action::Attach | Action::Detach => must_be_root(),
            _ => Ok(()),
        }
    }
}

fn parse_uid_base(arg: &str) -> Result<libc::uid_t> {
    if arg == "foreign" {
        return Ok(FOREIGN_UID_BASE);
    }
    let base = parse_uid(arg).inspect_err(|e| {
        log_error_errno_field!(e, "Failed to parse UID base: {arg}");
    })?;
    if base & 0xffff != 0 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Selected UID base not a multiple of 64K: {base}"
        ));
    }
    if base != 0 && !uid_is_container(base) && !uid_is_foreign(base) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Selected UID range is not in the container range, nor the foreign one, refusing."
        ));
    }
    Ok(base)
}

/// Returns false if there is nothing more to do.
fn parse_argv(argv: Vec<OsString>, args: &mut Args) -> Result<bool> {
    use DissectImageFlags as F;
    let (mut system_scope_requested, mut user_scope_requested) = (false, false);
    let mut opts = CLI.option_parser(argv).namespace(NAMESPACE_DISSECT);
    while let Some(option) = opts.option_parse()? {
        let arg = opts.optional_arg().unwrap_or_default();
        match option {
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "no-legend" => args.legend = false,
            "mkdir" => args.flags |= F::MKDIR,
            "rmdir" => args.rmdir = true,
            "read-only" => args.flags |= F::READ_ONLY,
            "discard" => {
                if !args.parse_discard(arg)? {
                    return Ok(false);
                }
            }
            "in-memory" => args.in_memory = true,
            "root-hash" => args.parse_root_hash(arg, PartitionDesignator::Root)?,
            "usr-hash" => args.parse_root_hash(arg, PartitionDesignator::Usr)?,
            "root-hash-sig" => args.parse_root_hash_sig(arg, PartitionDesignator::Root)?,
            "usr-hash-sig" => args.parse_root_hash_sig(arg, PartitionDesignator::Usr)?,
            "verity-data" => args.verity_settings.data_path = parse_path_argument(arg, false)?,
            "fsck" => args.set_boolean_flag(F::FSCK, option, arg)?,
            "growfs" => args.set_boolean_flag(F::GROWFS, option, arg)?,
            "json" => match parse_json_argument(arg)? {
                Some(flags) => args.json_format_flags = flags,
                None => return Ok(false),
            },
            "loop-ref" => {
                // As large as the field that the kernel has for it
                if arg.len() >= 64 {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Loop device ref string '{arg}' is too long."
                    ));
                }
                args.loop_ref = Some(arg.to_owned()).filter(|a| !a.is_empty());
                args.loop_ref_auto = false;
            }
            "loop-ref-auto" => {
                args.loop_ref = None;
                args.loop_ref_auto = true;
            }
            "image-policy" => args.image_policy = Some(parse_image_policy_argument(arg)?),
            "mtree-hash" => {
                args.mtree_hash = parse_boolean_argument("--mtree-hash=", Some(arg))?;
            }
            "system" => system_scope_requested = true,
            "user" => user_scope_requested = true,
            "all" => args.all = true,
            "quiet" => args.quiet = true,
            "image-filter" => {
                args.image_filter = image_filter_parse(arg).map_err(|e| {
                    log_error_errno_field!(e, "Failed to parse image filter expression: {arg}")
                })?;
            }
            "copy-ownership" => {
                args.copy_ownership = parse_tristate_argument_with_auto("--copy-ownership=", arg)?;
            }
            "help" => {
                return CLI
                    .command_print_help(Some(args.pager_flags))
                    .map(|_| false);
            }
            "version" => {
                sd_shared::build::version();
                return Ok(false);
            }
            "mount" => args.action = Action::Mount,
            "M" => {
                args.action = Action::Mount;
                args.flags |= F::MKDIR;
            }
            "umount" => args.action = Action::Umount,
            "U" => {
                args.action = Action::Umount;
                args.rmdir = true;
            }
            "attach" => args.action = Action::Attach,
            "detach" => args.action = Action::Detach,
            "list" => {
                args.action = Action::List;
                args.flags |= F::READ_ONLY;
            }
            "mtree" => {
                args.action = Action::Mtree;
                args.flags |= F::READ_ONLY;
            }
            "with" => args.action = Action::With,
            "copy-from" => {
                args.action = Action::CopyFrom;
                args.flags |= F::READ_ONLY;
            }
            "copy-to" => args.action = Action::CopyTo,
            "make-archive" => {
                dlopen_libarchive(LOG_ERR)?;
                args.action = Action::MakeArchive;
            }
            "discover" => args.action = Action::Discover,
            "validate" => args.action = Action::Validate,
            "shift" => args.action = Action::Shift,
            "introspect-cli" => return CLI.introspect_cli(args.json_format_flags).map(|_| false),
            // Every option of the table has an arm.
            _ => return Err(Errno::EINVAL),
        }
    }
    args.runtime_scope = match (system_scope_requested, user_scope_requested) {
        (true, false) => Some(RuntimeScope::System),
        (false, true) => Some(RuntimeScope::User),
        _ => None,
    };
    args.parse_positional(&opts.args())?;

    match getenv_bool("SYSTEMD_USE_MOUNTFSD") {
        Ok(b) => args.via_service = b,
        Err(Errno::ENXIO) => {}
        Err(e) => {
            return Err(log_error_errno!(e, "Failed to parse $SYSTEMD_USE_MOUNTFSD"));
        }
    }
    args.check_privileges()?;
    args.flags.set(
        F::ALLOW_INTERACTIVE_AUTH,
        isatty_safe(std::io::stdin().as_fd()),
    );
    Ok(true)
}

/// The command line that mount(8) has for its external helpers. Returns false if there is nothing more to do.
fn parse_argv_as_mount_helper(argv: Vec<OsString>, args: &mut Args) -> Result<bool> {
    use DissectImageFlags as F;
    let mut options = None;
    let mut fake = false;
    let mut opts = CLI.option_parser(argv).namespace(NAMESPACE_MOUNT);
    while let Some(option) = opts.option_parse()? {
        match option {
            "f" => fake = true,
            "o" => options = Some(opts.arg().to_owned()),
            "t" => {
                if opts.arg() != "ddi" {
                    log_debug!("Unexpected file system type '{}', ignoring.", opts.arg());
                }
            }
            "N" => {
                return Err(log_error_synthetic!(
                    Errno::EOPNOTSUPP,
                    "Option -{option} is not implemented, refusing."
                ));
            }
            // Sloppy options, no mtab, and verbose
            _ => log_debug!("Ignoring option -{option}, not implemented."),
        }
    }
    let positional = opts.args();
    let [image, path] = positional.as_slice() else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Expected an image file path and target directory as only argument."
        ));
    };

    let mut p = options.as_deref();
    while let Some(word) = extract_first_word(&mut p, Some(","), ExtractFlags::KEEP_QUOTE)
        .map_err(|e| log_error_errno!(e, "Failed to extract mount option"))?
    {
        match word.as_str() {
            "ro" => args.flags |= F::READ_ONLY,
            "rw" => args.flags -= F::READ_ONLY,
            "discard" => args.flags |= F::DISCARD_ANY,
            "nodiscard" => args.flags -= F::DISCARD_ANY,
            _ => {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Unknown mount option '{word}'."
                ));
            }
        }
    }
    if fake {
        return Ok(false);
    }

    args.image = parse_path_argument(image, false)?;
    args.path = parse_path_argument(path, false)?;
    args.flags |= F::REQUIRE_ROOT;
    args.action = Action::Mount;
    Ok(true)
}

/// An image that is ready to be mounted, with what it takes for that.
pub struct Opened {
    // Dropped in this order, as each is in use by the one before.
    pub m: DissectedImage,
    /// `None` if systemd-mountfsd has it
    pub d: Option<Rc<LoopDevice>>,
    pub userns_fd: Option<OwnedFd>,
}

/// `None` if we may not do that ourselves.
fn open_image_locally(args: &mut Args, image: &str) -> Result<Option<Opened>> {
    use DissectImageFlags as F;
    let open_flags = args
        .flags
        .contains(F::DEVICE_READ_ONLY)
        .then_some(OFlag::O_RDONLY);
    let mut loop_flags = if args.flags.contains(F::NO_PARTITION_TABLE) {
        0
    } else {
        LO_FLAGS_PARTSCAN
    };
    // Whoever gets the device may put a partition table on it, so it has to be a real loop device.
    if args.action == Action::Attach {
        loop_flags |= LOOP_DEVICE_MAY_POPULATE_PARTITION_TABLE;
    }
    let make = if args.in_memory {
        loop_device_make_by_path_memory
    } else {
        loop_device_make_by_path
    };
    let d = match make(image, open_flags, u32::MAX, loop_flags, libc::LOCK_SH) {
        Ok(d) => d,
        Err(e)
            if (e == Errno::ENOENT || errno_is_privilege(e)) && args.action != Action::Attach =>
        {
            log_debug_errno!(
                e,
                "Lacking permissions or missing /dev/loop-control to set up loopback block device for {image}, using service"
            );
            return Ok(None);
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to set up loopback device for {image}"
            ));
        }
    };
    if let Some(loop_ref) = args.loop_ref.as_deref().filter(|_| !d.is_foreign())
        && let Err(e) = loop_device_set_filename(&d, Some(loop_ref))
    {
        log_warning_errno!(
            e,
            "Failed to set loop reference string to '{loop_ref}', ignoring"
        );
    }

    let verity = &mut args.verity_settings;
    let policy = args.image_policy.as_ref();
    let mut m = dissect_loop_device_and_warn(
        &d,
        Some(verity),
        None,
        policy,
        args.image_filter.as_ref(),
        args.flags,
    )?;
    if args.action != Action::Attach {
        dissected_image_load_verity_sig_partition(&mut m, d.fd(), verity)
            .map_err(|e| log_error_errno!(e, "Failed to load verity signature partition"))?;
        dissected_image_guess_verity_roothash(&mut m, verity)
            .map_err(|e| log_error_errno!(e, "Failed to guess verity root hash"))?;
    }
    if !matches!(args.action, Action::Attach | Action::Dissect) {
        let password = getenv_steal_erase("PASSWORD")
            .map_err(|e| log_error_errno!(e, "Failed to acquire password from environment"))?;
        let r = dissected_image_decrypt_interactively(
            &mut m,
            password.as_deref(),
            Some(verity),
            policy,
            args.flags,
        );
        explicit_bzero_safe(&mut password.unwrap_or_default().into_bytes());
        r?;
    }
    Ok(Some(Opened {
        m,
        d: Some(d),
        userns_fd: None,
    }))
}

fn open_image_via_service(args: &Args, image: &str) -> Result<Opened> {
    if args.in_memory {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "--in-memory= not supported when operating via systemd-mountfsd."
        ));
    }
    if args.loop_ref.is_some() || args.loop_ref_auto {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "--loop-ref=/--loop-ref-auto not supported when operating via systemd-mountfsd."
        ));
    }
    // What is mounted or copied for others needs the UIDs that they see.
    let userns_fd = match args.action {
        Action::Mount | Action::With | Action::CopyFrom | Action::CopyTo => None,
        _ => Some(
            nsresource_allocate_userns(None, None, NSRESOURCE_UIDS_64K).map_err(|e| {
                log_error_errno!(e, "Failed to allocate user namespace with 64K users")
            })?,
        ),
    };
    let m = mountfsd_mount_image(
        None,
        image,
        userns_fd.as_ref().map(|fd| fd.as_fd()),
        None,
        args.image_policy.as_ref(),
        Some(&args.verity_settings),
        args.flags,
    )
    .map_err(|e| log_error_errno!(e, "Failed to mount image via mountfsd"))?;
    Ok(Opened {
        m,
        d: None,
        userns_fd,
    })
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    let mut args = Args::default();
    let go_on = if invoked_as().contains("mount.ddi") {
        parse_argv_as_mount_helper(argv, &mut args)?
    } else {
        parse_argv(argv, &mut args)?
    };
    if !go_on {
        return Ok(0);
    }

    let pick = |path: &mut Option<String>, filter: PickFilter| -> Result {
        if let Some(p) = path {
            path_pick_update_warn(p, &[filter], PickFlags::ARCHITECTURE | PickFlags::TRIES)?;
        }
        Ok(())
    };
    pick(&mut args.image, PICK_FILTER_IMAGE_RAW)?;
    pick(&mut args.root, PICK_FILTER_IMAGE_DIR)?;

    match args.action {
        Action::Umount => return actions::umount(&args),
        Action::Detach => return actions::detach(args.image.as_deref().unwrap_or_default()),
        Action::Discover => return actions::discover(&args),
        _ => {}
    }

    let image = args.image.clone();
    if let Some(image) = &image {
        verity_settings_load(&mut args.verity_settings, image, None, None)
            .map_err(|e| log_error_errno!(e, "Failed to read verity artifacts for {image}"))?;
        // Verity data outside of the image is for a file system.
        if args.verity_settings.data_path.is_some() {
            args.flags |= DissectImageFlags::NO_PARTITION_TABLE;
        }
    }
    if args.loop_ref.is_none() && args.loop_ref_auto {
        let image = image.as_deref().unwrap_or_default();
        args.loop_ref = Some(path_extract_filename(image).map_err(|e| {
            log_error_errno!(e, "Failed to extract file name from image path '{image}'")
        })?);
    }
    if args.action == Action::Validate {
        return actions::validate(&args);
    }

    let opened = match &image {
        Some(image) => {
            let mut opened = None;
            if !args.via_service {
                opened = open_image_locally(&mut args, image)?;
            }
            Some(match opened {
                Some(o) => o,
                None => open_image_via_service(&args, image)?,
            })
        }
        None => None,
    };
    match (args.action, opened) {
        (Action::Attach, Some(o)) => actions::attach(&args, o),
        (Action::Dissect, Some(o)) => dissect::dissect(&args, o),
        (Action::Mount, Some(o)) => actions::mount(&args, o),
        (Action::With, Some(o)) => actions::with(&args, o),
        (_, o) => files::list_or_mtree_or_copy_or_make_archive(&args, o),
    }
}

fn main() -> ExitCode {
    main_function(run)
}

#[cfg(test)]
mod tests {
    use super::*;
    use DissectImageFlags as F;

    fn argv(l: &[&str]) -> Vec<OsString> {
        l.iter().map(OsString::from).collect()
    }

    #[test]
    fn uid_bases_are_those_of_containers() {
        assert_eq!(parse_uid_base("foreign"), Ok(FOREIGN_UID_BASE));
        assert_eq!(parse_uid_base("0"), Ok(0));
        assert_eq!(parse_uid_base("524288"), Ok(524288));
        for s in ["65536", "524289", "x", ""] {
            assert!(parse_uid_base(s).is_err(), "{s}");
        }
    }

    #[test]
    fn root_and_usr_hash_exclude_each_other() {
        let hash = "00112233445566778899aabbccddeeff";
        let mut args = Args::default();
        args.parse_root_hash(hash, PartitionDesignator::Usr)
            .unwrap();
        args.parse_root_hash_sig("base64:AAAA", PartitionDesignator::Usr)
            .unwrap();
        assert_eq!(args.verity_settings.root_hash_sig, [0; 3]);
        let r = args.parse_root_hash(hash, PartitionDesignator::Root);
        assert_eq!(r, Err(Errno::EINVAL));
        // Less than 128 bits
        let r = args.parse_root_hash("0011", PartitionDesignator::Usr);
        assert_eq!(r, Err(Errno::EINVAL));
    }

    #[test]
    fn options_of_mount() {
        let mut args = Args::default();
        let l = [
            "mount.ddi",
            "/a",
            "/b",
            "-n",
            "-t",
            "ddi",
            "-o",
            "ro,discard",
        ];
        assert_eq!(parse_argv_as_mount_helper(argv(&l), &mut args), Ok(true));
        assert_eq!(args.action, Action::Mount);
        assert_eq!(args.image.as_deref(), Some("/a"));
        assert_eq!(args.path.as_deref(), Some("/b"));
        assert!(
            args.flags
                .contains(F::READ_ONLY | F::DISCARD_ANY | F::REQUIRE_ROOT)
        );

        let l = ["mount.ddi", "-f", "/a", "/b"];
        let r = parse_argv_as_mount_helper(argv(&l), &mut Args::default());
        assert_eq!(r, Ok(false));
        let l = ["mount.ddi", "/a", "/b", "-o", "noatime"];
        let r = parse_argv_as_mount_helper(argv(&l), &mut Args::default());
        assert_eq!(r, Err(Errno::EINVAL));
    }

    #[test]
    fn where_to_copy() {
        let l = |l: &[&str]| l.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let parse = |action, args: &[&str]| {
            let mut a = Args {
                action,
                ..Args::default()
            };
            a.parse_positional(&l(args)).map(|()| (a.source, a.target))
        };
        let ok = |s: &str, t: Option<&str>| Ok((s.to_owned(), t.map(str::to_owned)));
        assert_eq!(parse(Action::CopyFrom, &["/", "a"]), ok("a", None));
        assert_eq!(
            parse(Action::CopyFrom, &["/", "a", "b"]),
            ok("a", Some("b"))
        );
        assert_eq!(parse(Action::CopyTo, &["/", "a"]), ok("-", Some("a")));
        assert_eq!(parse(Action::CopyTo, &["/", "a", "b"]), ok("a", Some("b")));
        assert_eq!(parse(Action::CopyTo, &["/"]), Err(Errno::EINVAL));
    }
}
