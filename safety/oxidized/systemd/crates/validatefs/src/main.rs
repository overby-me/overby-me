//! systemd-validatefs: `src/validatefs/validatefs.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    required: "libblkid.so.1";
}

use std::ffi::OsString;
use std::os::fd::{AsFd, BorrowedFd};
use std::process::ExitCode;

use nix::fcntl::OFlag;
use sd_basic::argv_util::get_program_name;
use sd_basic::chase::{ChaseFlags, chase_and_open_full};
use sd_basic::errno::errno_is_not_supported;
use sd_basic::gpt::gpt_partition_type_uuid_to_string;
use sd_basic::id128::{Id128, sd_id128_from_string};
use sd_basic::initrd_util::in_initrd;
use sd_basic::log::LOG_ERR;
use sd_basic::mountpoint_util::is_mount_point_at;
use sd_basic::path_util::{
    path_equal, path_is_absolute, path_is_normalized, path_join, path_startswith,
};
use sd_basic::string_util::string_has_cc;
use sd_basic::xattr_util::getxattr_at_strv;
use sd_basic::{Errno, Result, log_error_errno, log_full_errno_field, log_info};
use sd_device::Device;
use sd_dissect::blockdev_util::{BlockDeviceLookupFlags, block_device_new_from_fd};
use sd_dissect::libblkid::{
    BLKID_PARTS_ENTRY_DETAILS, BLKID_SUBLKS_LABEL, BLKID_SUBLKS_TYPE, BlkidProbe,
};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option_long};
use sd_shared::parse_argument::parse_path_argument;
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-validatefs"],
    abstract_: "Check file system validation constraints.",
    argspec: &["MOUNTPOINT"],
    man_pages: &["systemd-validatefs@.service(8)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option_long(
        "root",
        "PATH|auto",
        "Operate relative to the specified path",
    ),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

struct Args {
    target: String,
    root: Option<String>,
}

/// None if there is nothing left to do.
#[expect(
    clippy::unreachable,
    reason = "the parser only returns what OPTIONS has"
)]
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut root = None;
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "root" if opts.arg() == "auto" => root = in_initrd().then(|| "/sysroot".to_owned()),
            "root" => {
                if !path_is_absolute(opts.arg()) {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "--root= argument must be 'auto' or absolute path, got: {}",
                        opts.arg()
                    ));
                }
                root = parse_path_argument(opts.arg(), true)?;
            }
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            _ => unreachable!(),
        }
    }

    let Ok([target]) = <[String; 1]>::try_from(opts.args()) else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "{} expects exactly one argument (the mount point).",
            get_program_name()
        ));
    };
    if let Some(root) = &root
        && path_startswith(&target, root).is_none()
    {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Specified path '{target}' does not start with specified root '{root}', refusing."
        ));
    }
    Ok(Some(Args { target, root }))
}

/// Where the file system says that it belongs. Nothing in a list means that everything is fine.
#[derive(Default)]
struct ValidateFields {
    gpt_type_uuid: Vec<Id128>,
    gpt_label: Vec<String>,
    mount_point: Vec<String>,
}

impl ValidateFields {
    fn is_empty(&self) -> bool {
        self.gpt_type_uuid.is_empty() && self.gpt_label.is_empty() && self.mount_point.is_empty()
    }

    fn gpt_type_uuid_as_string(&self) -> String {
        let one = |u: &Id128| match gpt_partition_type_uuid_to_string(*u) {
            Some(id) => format!("{} ({id})", u.to_uuid_string()),
            None => u.to_uuid_string(),
        };
        let all: Vec<_> = self.gpt_type_uuid.iter().map(one).collect();
        all.join(", ")
    }
}

fn read_xattr(fd: BorrowedFd, name: &str) -> Result<Vec<String>> {
    match getxattr_at_strv(fd, "", name, libc::AT_EMPTY_PATH) {
        Err(e) if e == Errno::ENODATA || errno_is_not_supported(e) => Ok(Vec::new()),
        r => r.map_err(|e| log_error_errno!(e, "Failed to read '{name}' xattr")),
    }
}

fn validate_fields_read(fd: BorrowedFd) -> Result<ValidateFields> {
    let mut f = ValidateFields::default();
    for i in read_xattr(fd, "user.validatefs.gpt_type_uuid")? {
        let id = sd_id128_from_string(&i).inspect_err(|e| {
            log_full_errno_field!(
                LOG_ERR,
                *e,
                "Failed to parse 'user.validatefs.gpt_type_uuid' xattr: {i}"
            );
        })?;
        f.gpt_type_uuid.push(id);
    }

    f.gpt_label = read_xattr(fd, "user.validatefs.gpt_label")?;
    if let Some(i) = f.gpt_label.iter().find(|i| string_has_cc(i, "")) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Extended attribute 'user.validatefs.gpt_label' contains invalid characters, refusing: {i}"
        ));
    }

    f.mount_point = read_xattr(fd, "user.validatefs.mount_point")?;
    let valid = |i: &str| !string_has_cc(i, "") && path_is_absolute(i) && path_is_normalized(i);
    if let Some(i) = f.mount_point.iter().find(|i| !valid(i)) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Path listed in extended attribute 'user.validatefs.mount_point' is not a valid, normalized, absolute path or contains invalid characters, refusing: {i}"
        ));
    }
    Ok(f)
}

fn validate_mount_point(root: Option<&str>, path: &str, f: &ValidateFields) -> Result {
    if f.mount_point.is_empty() {
        return Ok(());
    }
    let matches = |i: &String| match root {
        Some(root) => path_equal(path, &path_join(&[root, i])),
        None => path_equal(path, i),
    };
    if f.mount_point.iter().any(matches) {
        return Ok(());
    }
    Err(log_error_synthetic!(
        Errno::EPERM,
        "File system is supposed to be mounted on one of {} only, but is mounted on {path}, refusing.",
        f.mount_point.join(", ")
    ))
}

fn validate_gpt_label(b: &BlkidProbe, f: &ValidateFields) -> Result {
    if f.gpt_label.is_empty() {
        return Ok(());
    }
    let v = b.lookup_value(c"PART_ENTRY_NAME").unwrap_or_default();
    if f.gpt_label.contains(&v) {
        return Ok(());
    }
    Err(log_error_synthetic!(
        Errno::EPERM,
        "File system is supposed to be placed in a partition with labels '{}' only, but is placed in one labelled '{v}', refusing.",
        f.gpt_label.join("', '")
    ))
}

fn validate_gpt_type(b: &BlkidProbe, f: &ValidateFields) -> Result {
    if f.gpt_type_uuid.is_empty() {
        return Ok(());
    }
    let Ok(id) = b.lookup_value_id128(c"PART_ENTRY_TYPE") else {
        return Err(log_error_synthetic!(
            Errno::EPERM,
            "File system is supposed to be placed in a partition of type UUIDs {} only, but has no type, refusing.",
            f.gpt_type_uuid_as_string()
        ));
    };
    if f.gpt_type_uuid.contains(&id) {
        return Ok(());
    }
    Err(log_error_synthetic!(
        Errno::EPERM,
        "File system is supposed to be placed in a partition of type UUIDs {} only, but has type '{}', refusing.",
        f.gpt_type_uuid_as_string(),
        id.to_uuid_string()
    ))
}

fn validate_gpt_metadata_one(d: &Device, path: &str, f: &ValidateFields) -> Result {
    let b = BlkidProbe::new(LOG_ERR)?;
    let block_fd = d
        .open(OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK)
        .map_err(|e| log_error_errno!(e, "Failed to open block device backing '{path}'"))?;
    b.set_device(block_fd.as_fd(), 0, 0)
        .map_err(|e| log_error_errno!(e, "Failed to set up block device prober for '{path}'"))?;
    let _ = b.enable_superblocks(true);
    let _ = b.set_superblocks_flags(BLKID_SUBLKS_TYPE | BLKID_SUBLKS_LABEL);
    let _ = b.enable_partitions(true);
    let _ = b.set_partitions_flags(BLKID_PARTS_ENTRY_DETAILS);

    match b.do_safeprobe() {
        Ok(true) => {}
        Ok(false) => {
            return Err(log_error_synthetic!(
                Errno::ENOPKG,
                "Found no file system label on block device '{path}'."
            ));
        }
        Err(Errno::EUCLEAN) => {
            return Err(log_error_synthetic!(
                Errno::ENOPKG,
                "Found multiple file system labels on block device '{path}'."
            ));
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to probe block device of '{path}'"
            ));
        }
    }
    if b.lookup_value(c"PART_ENTRY_SCHEME").as_deref() != Some("gpt") {
        return Err(log_error_synthetic!(
            Errno::EPERM,
            "File system is supposed to be on a GPT partition table, but is not, refusing."
        ));
    }
    validate_gpt_label(&b, f)?;
    validate_gpt_type(&b, f)
}

fn validate_gpt_metadata(fd: BorrowedFd, path: &str, f: &ValidateFields) -> Result {
    if f.gpt_label.is_empty() && f.gpt_type_uuid.is_empty() {
        return Ok(());
    }
    let find = |e| log_error_errno!(e, "Failed to find block device backing '{path}'");
    let d = block_device_new_from_fd(fd, BlockDeviceLookupFlags::BACKING).map_err(find)?;

    // The partition is what a stacked device is made of, so look at those below.
    let mut slaves = d.children().unwrap_or_default();
    slaves.retain(|(suffix, _)| path_startswith(suffix, "slaves").is_some());
    for (_, child) in &slaves {
        validate_gpt_metadata_one(child, path, f)?;
    }
    if slaves.is_empty() {
        validate_gpt_metadata_one(&d, path, f)?;
    }
    Ok(())
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };
    let root = args.root.as_deref();
    let target = &args.target;

    let (resolved, target_fd) = chase_and_open_full(
        target,
        root,
        ChaseFlags::MUST_BE_DIRECTORY,
        OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
    )
    .map_err(|e| log_error_errno!(e, "Failed to open directory '{target}'"))?;
    let is_mount_point = is_mount_point_at(target_fd.as_fd(), "", 0).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to determine whether '{resolved}' is a mount point"
        )
    })?;
    if !is_mount_point {
        return Err(log_error_synthetic!(
            Errno::ENOTDIR,
            "Directory '{resolved}' is not a mount point."
        ));
    }

    let f = validate_fields_read(target_fd.as_fd())?;
    if f.is_empty() {
        log_info!("File system '{resolved}' has no validation constraints set, not validating.");
        return Ok(0);
    }
    validate_mount_point(root, &resolved, &f)?;
    validate_gpt_metadata(target_fd.as_fd(), &resolved, &f)?;
    log_info!("File system '{resolved}' passed validation constraints, proceeding.");
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
