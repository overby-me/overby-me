//! `org.freedesktop.import1`: the D-Bus interface of `src/import/importd.c`.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use nix::fcntl::OFlag;
use nix::sys::stat::fstat;
use sd_basic::errno::strerror;
use sd_basic::fd_util::{fd_verify_safe_flags, fd_verify_safe_flags_full};
use sd_basic::os_util::{ImageClass, image_name_is_valid};
use sd_basic::parse_util::safe_atou;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::stat_util::fd_verify_directory;
use sd_basic::web_util::{file_url_is_valid, http_url_is_valid};
use sd_basic::{Errno, log_warning_errno};
use sd_bus::bus_objects::{
    ObjectContext, SD_BUS_VTABLE_PROPERTY_CONST as CONST,
    SD_BUS_VTABLE_UNPRIVILEGED as UNPRIVILEGED, VtableEntry,
};
use sd_bus::bus_util::bus_log_parse_error;
use sd_bus::names::{
    BUS_ERROR_NO_SUCH_TRANSFER, BUS_ERROR_TRANSFER_IN_PROGRESS, SD_BUS_ERROR_INVALID_ARGS,
};
use sd_bus::{BusResult, Error, Message, ObjectPath, UnixFd, Vtable};
use sd_daemon_shared::bus_object::BusObjectImplementation;
use sd_daemon_shared::bus_polkit::bus_verify_polkit_async;
use sd_machine_shared::discover_image::{image_discover, image_is_read_only, image_setup_pool};
use sd_shared::import_util::ImportVerify;
use systemd_import::import_common::ImportFlags;
use systemd_import::oci_util::oci_ref_valid;

use crate::importd_transfer::{Transfer, TransferType, transfer_free, transfer_start};
use crate::{Manager, Object};

const TRANSFER_PREFIX: &str = "/org/freedesktop/import1/transfer/_";

fn invalid_args(message: impl Into<String>) -> Error {
    Error::new(SD_BUS_ERROR_INVALID_ARGS, message)
}

/// False if polkit is being asked. Then the handler has to return, and is called again.
fn verify(m: &mut Manager, message: &Message, action: &str) -> BusResult<bool> {
    bus_verify_polkit_async(m, message, action, &[])
}

/// The same, but the instance of a user allows everything.
fn verify_unless_user(m: &mut Manager, message: &Message, action: &str) -> BusResult<bool> {
    if m.runtime_scope == RuntimeScope::User {
        return Ok(true);
    }
    verify(m, message, action)
}

fn parse_class(s: &str) -> BusResult<ImageClass> {
    ImageClass::from_string(s).ok_or_else(|| invalid_args(format!("Image class '{s}' not known")))
}

fn parse_optional_class(s: &str) -> BusResult<Option<ImageClass>> {
    if s.is_empty() {
        return Ok(None);
    }
    parse_class(s).map(Some)
}

fn parse_flags(flags: u64, allowed: ImportFlags) -> BusResult<ImportFlags> {
    ImportFlags::from_bits(flags)
        .filter(|f| allowed.contains(*f))
        .ok_or_else(|| invalid_args(format!("Flags 0x{flags:x} invalid")))
}

fn force_and_read_only(force: bool, read_only: bool) -> ImportFlags {
    let mut flags = ImportFlags::empty();
    flags.set(ImportFlags::FORCE, force);
    flags.set(ImportFlags::READ_ONLY, read_only);
    flags
}

fn check_local_name(local: &str) -> BusResult {
    if !image_name_is_valid(local) {
        return Err(invalid_args(format!("Local image name {local} is invalid")));
    }
    Ok(())
}

fn setup_pool(m: &Manager, class: ImageClass) -> BusResult {
    if class != ImageClass::Machine {
        return Ok(());
    }
    image_setup_pool(
        m.runtime_scope,
        class,
        m.use_btrfs_subvol,
        m.use_btrfs_quota,
    )
    .map_err(|e| Error::from_errno(e, format!("Failed to set up machine pool: {}", strerror(e))))
}

fn is_ex(message: &Message) -> bool {
    message.member().is_some_and(|m| m.ends_with("Ex"))
}

fn member_starts_with(message: &Message, prefix: &str) -> bool {
    message.member().is_some_and(|m| m.starts_with(prefix))
}

fn verify_file_or_fifo(fd: BorrowedFd) -> BusResult {
    fd_verify_safe_flags(fd)?;
    match fstat(fd)?.st_mode & libc::S_IFMT {
        libc::S_IFREG | libc::S_IFIFO => Ok(()),
        _ => Err(Errno::EINVAL.into()),
    }
}

fn start_and_reply(m: &mut Manager, message: &Message, t: Transfer) -> BusResult {
    let id = transfer_start(m, t)?;
    let path = ObjectPath::new(m.transfers[&id].object_path.clone());
    message
        .reply_method_return(&(id, path))
        .inspect_err(|_| transfer_free(m, id))?;
    Ok(())
}

/// The arguments that all the methods for importing have.
fn read_import_arguments(
    message: &Message,
) -> BusResult<(OwnedFd, String, ImageClass, ImportFlags)> {
    if is_ex(message) {
        let (UnixFd(fd), local, class, flags): (UnixFd, &str, &str, u64) = message.read_args()?;
        let class = parse_class(class)?;
        let flags = parse_flags(flags, ImportFlags::READ_ONLY | ImportFlags::FORCE)?;
        Ok((fd, local.to_owned(), class, flags))
    } else {
        let (UnixFd(fd), local, force, read_only): (UnixFd, &str, bool, bool) =
            message.read_args()?;
        Ok((
            fd,
            local.to_owned(),
            ImageClass::Machine,
            force_and_read_only(force, read_only),
        ))
    }
}

fn method_import_tar_or_raw(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    if !verify_unless_user(m, message, "org.freedesktop.import1.import")? {
        return Ok(());
    }
    let (fd, local, class, flags) = read_import_arguments(message)?;
    verify_file_or_fifo(fd.as_fd())?;
    check_local_name(&local)?;
    setup_pool(m, class)?;

    let kind = if member_starts_with(message, "ImportTar") {
        TransferType::ImportTar
    } else {
        TransferType::ImportRaw
    };
    let mut t = Transfer::new(kind, class, flags);
    t.local = Some(local);
    t.stdin_fd = Some(fd);
    start_and_reply(m, message, t)
}

fn method_import_fs(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    if !verify_unless_user(m, message, "org.freedesktop.import1.import")? {
        return Ok(());
    }
    let (fd, local, class, flags) = read_import_arguments(message)?;
    fd_verify_safe_flags_full(fd.as_fd(), OFlag::O_DIRECTORY)?;
    fd_verify_directory(fd.as_fd())?;
    check_local_name(&local)?;
    setup_pool(m, class)?;

    let mut t = Transfer::new(TransferType::ImportFs, class, flags);
    t.local = Some(local);
    t.stdin_fd = Some(fd);
    start_and_reply(m, message, t)
}

fn method_export_tar_or_raw(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    if !verify_unless_user(m, message, "org.freedesktop.import1.export")? {
        return Ok(());
    }
    let (local, class, fd, format) = if is_ex(message) {
        let (local, class, UnixFd(fd), format, flags): (&str, &str, UnixFd, &str, u64) =
            message.read_args()?;
        let class = parse_class(class)?;
        parse_flags(flags, ImportFlags::empty())?;
        (local, class, fd, format)
    } else {
        let (local, UnixFd(fd), format): (&str, UnixFd, &str) = message.read_args()?;
        (local, ImageClass::Machine, fd, format)
    };
    check_local_name(local)?;
    verify_file_or_fifo(fd.as_fd())?;

    let kind = if member_starts_with(message, "ExportTar") {
        TransferType::ExportTar
    } else {
        TransferType::ExportRaw
    };
    let mut t = Transfer::new(kind, class, ImportFlags::empty());
    t.format = Some(format.to_owned()).filter(|f| !f.is_empty());
    t.local = Some(local.to_owned());
    t.stdout_fd = Some(fd);
    start_and_reply(m, message, t)
}

fn method_pull_tar_or_raw_or_oci(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    if !verify_unless_user(m, message, "org.freedesktop.import1.pull")? {
        return Ok(());
    }
    let kind = if member_starts_with(message, "PullTar") {
        TransferType::PullTar
    } else if member_starts_with(message, "PullRaw") {
        TransferType::PullRaw
    } else {
        TransferType::PullOci
    };

    let force_or_read_only = ImportFlags::FORCE | ImportFlags::READ_ONLY;
    let (remote, local, class, verify, flags): (&str, &str, ImageClass, &str, ImportFlags) =
        if kind == TransferType::PullOci {
            let (remote, local, class, flags): (&str, &str, &str, u64) = message.read_args()?;
            let class = parse_class(class)?;
            let flags = parse_flags(flags, force_or_read_only)?;
            (remote, local, class, "", flags)
        } else if is_ex(message) {
            let (remote, local, class, verify, flags): (&str, &str, &str, &str, u64) =
                message.read_args()?;
            let class = parse_class(class)?;
            let allowed = force_or_read_only | ImportFlags::PULL_KEEP_DOWNLOAD;
            (remote, local, class, verify, parse_flags(flags, allowed)?)
        } else {
            let (remote, local, verify, force): (&str, &str, &str, bool) = message.read_args()?;
            let flags = force_and_read_only(force, false);
            (remote, local, ImageClass::Machine, verify, flags)
        };

    if kind == TransferType::PullOci {
        if !oci_ref_valid(remote) {
            return Err(invalid_args(format!("Reference '{remote}' is invalid")));
        }
    } else if !http_url_is_valid(remote) && !file_url_is_valid(remote) {
        return Err(invalid_args(format!("URL '{remote}' is invalid")));
    }

    let local = Some(local).filter(|l| !l.is_empty());
    if let Some(local) = local {
        check_local_name(local)?;
    }

    let verify = match verify {
        _ if kind == TransferType::PullOci => None,
        "" => Some(ImportVerify::Signature),
        s => Some(
            ImportVerify::from_string(s)
                .ok_or_else(|| invalid_args(format!("Unknown verification mode {s}")))?,
        ),
    };

    setup_pool(m, class)?;

    if m.has_transfer(kind, remote) {
        return Err(Error::new(
            BUS_ERROR_TRANSFER_IN_PROGRESS,
            format!("Transfer for {remote} already in progress."),
        ));
    }

    let mut t = Transfer::new(kind, class, flags);
    t.verify = verify;
    t.remote = Some(remote.to_owned());
    t.local = local.map(str::to_owned);
    start_and_reply(m, message, t)
}

fn method_list_transfers(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    let path = |t: &Transfer| ObjectPath::new(t.object_path.clone());
    if !is_ex(message) {
        let l: Vec<_> = m
            .transfers
            .values()
            .map(|t| {
                (
                    t.id,
                    t.kind.as_str(),
                    t.remote.as_deref(),
                    t.local.as_deref(),
                    t.percent_as_double(),
                    path(t),
                )
            })
            .collect();
        return Ok(message.reply_method_return(&(l,))?);
    }

    let (class, flags): (&str, u64) = message.read_args().map_err(bus_log_parse_error)?;
    let class = parse_optional_class(class)?;
    parse_flags(flags, ImportFlags::empty())?;
    let l: Vec<_> = m
        .transfers
        .values()
        .filter(|t| class.is_none_or(|class| class == t.class))
        .map(|t| {
            (
                t.id,
                t.kind.as_str(),
                t.remote.as_deref(),
                t.local.as_deref(),
                t.class.as_str(),
                t.percent_as_double(),
                path(t),
            )
        })
        .collect();
    Ok(message.reply_method_return(&(l,))?)
}

fn cancel(m: &mut Manager, id: u32, message: &Message) -> BusResult {
    let t = m.transfers.get_mut(&id).ok_or_else(|| {
        Error::new(
            BUS_ERROR_NO_SUCH_TRANSFER,
            format!("No transfer by id {id}"),
        )
    })?;
    t.cancel()?;
    Ok(message.reply_method_return(&())?)
}

fn method_cancel(m: &mut Manager, o: &Object, message: &Message) -> BusResult {
    if !verify(m, message, "org.freedesktop.import1.cancel")? {
        return Ok(());
    }
    match o {
        Object::Transfer(id) => cancel(m, *id, message),
        Object::Manager => Err(Errno::EINVAL.into()),
    }
}

fn method_cancel_transfer(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    if !verify(m, message, "org.freedesktop.import1.cancel")? {
        return Ok(());
    }
    let id: u32 = message.read()?;
    if id == 0 {
        return Err(invalid_args("Invalid transfer id"));
    }
    cancel(m, id, message)
}

fn method_list_images(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    let (class, flags): (&str, u64) = message.read_args()?;
    let class = parse_optional_class(class)?;
    parse_flags(flags, ImportFlags::empty())?;

    let mut images = Vec::new();
    for c in ImageClass::ALL {
        if class.is_some_and(|class| class != *c) {
            continue;
        }
        match image_discover(Some(m.runtime_scope), *c, None) {
            Ok(found) => images.extend(found.into_values()),
            Err(e) if class.is_some() => return Err(e.into()),
            Err(e) => {
                log_warning_errno!(e, "Failed to discover images of type {c}");
            }
        }
    }
    let l: Vec<_> = images
        .iter()
        .map(|i| {
            (
                i.class.map(ImageClass::as_str),
                i.name.as_str(),
                i.image_type.as_str(),
                i.path.as_str(),
                image_is_read_only(i),
                i.crtime,
                i.mtime,
                i.usage,
                i.usage_exclusive,
                i.limit,
                i.limit_exclusive,
            )
        })
        .collect();
    Ok(message.reply_method_return(&(l,))?)
}

fn transfer_object_find(m: &mut Manager, c: &ObjectContext<'_>) -> BusResult<Option<Object>> {
    Ok(c.path
        .strip_prefix(TRANSFER_PREFIX)
        .and_then(|p| safe_atou(p).ok())
        .filter(|id| m.transfers.contains_key(id))
        .map(Object::Transfer))
}

fn transfer_node_enumerator(m: &mut Manager, _: &ObjectContext<'_>) -> BusResult<Vec<String>> {
    Ok(m.transfers
        .values()
        .map(|t| t.object_path.clone())
        .collect())
}

macro_rules! property {
    ($name:literal, $signature:literal, $flags:expr, |$transfer:ident| $value:expr) => {
        Vtable::property(
            $name,
            $signature,
            |m, o, reply| {
                let Object::Transfer(id) = o else {
                    return Err(Errno::EINVAL.into());
                };
                let $transfer = m.transfers.get(id).ok_or(Errno::ENOENT)?;
                Ok(reply.append(&$value)?)
            },
            $flags,
        )
    };
}

const TRANSFER_ENTRIES: &[VtableEntry<Manager, Object>] = &[
    property!("Id", "u", CONST, |t| t.id),
    property!("Local", "s", CONST, |t| t.local),
    property!("Remote", "s", CONST, |t| t.remote),
    property!("Type", "s", CONST, |t| *t.kind.as_str()),
    property!("Verify", "s", CONST, |t| t.verify.map(ImportVerify::as_str)),
    property!("Progress", "d", 0, |t| t.percent_as_double()),
    Vtable::method("Cancel", &[], &[], method_cancel, UNPRIVILEGED),
    Vtable::signal("LogMessage", &[("u", "priority"), ("s", "line")], 0),
    Vtable::signal("ProgressUpdate", &[("d", "progress")], 0),
];
static TRANSFER_VTABLE: Vtable<Manager, Object> = Vtable::new(0, TRANSFER_ENTRIES);

const TRANSFER_OBJECT: BusObjectImplementation<Manager, Object> = BusObjectImplementation {
    fallback_vtables: &[(&TRANSFER_VTABLE, transfer_object_find)],
    node_enumerator: Some(transfer_node_enumerator),
    ..BusObjectImplementation::new(
        "/org/freedesktop/import1/transfer",
        "org.freedesktop.import1.Transfer",
    )
};

type Args = &'static [(&'static str, &'static str)];
type Method = fn(&mut Manager, &Object, &Message) -> BusResult;

const TRANSFER_RESULT: Args = &[("u", "transfer_id"), ("o", "transfer_path")];
const IMPORT_ARGS: Args = &[
    ("h", "fd"),
    ("s", "local_name"),
    ("b", "force"),
    ("b", "read_only"),
];
const IMPORT_EX_ARGS: Args = &[
    ("h", "fd"),
    ("s", "local_name"),
    ("s", "class"),
    ("t", "flags"),
];
const EXPORT_ARGS: Args = &[("s", "local_name"), ("h", "fd"), ("s", "format")];
const EXPORT_EX_ARGS: Args = &[
    ("s", "local_name"),
    ("s", "class"),
    ("h", "fd"),
    ("s", "format"),
    ("t", "flags"),
];
const PULL_ARGS: Args = &[
    ("s", "url"),
    ("s", "local_name"),
    ("s", "verify_mode"),
    ("b", "force"),
];
const PULL_EX_ARGS: Args = &[
    ("s", "url"),
    ("s", "local_name"),
    ("s", "class"),
    ("s", "verify_mode"),
    ("t", "flags"),
];
const PULL_OCI_ARGS: Args = &[
    ("s", "ref"),
    ("s", "local_name"),
    ("s", "class"),
    ("t", "flags"),
];
const LIST_ARGS: Args = &[("s", "class"), ("t", "flags")];

const fn transfer(member: &'static str, args: Args, f: Method) -> VtableEntry<Manager, Object> {
    Vtable::method(member, args, TRANSFER_RESULT, f, UNPRIVILEGED)
}

const fn method(
    member: &'static str,
    args: Args,
    result: Args,
    f: Method,
) -> VtableEntry<Manager, Object> {
    Vtable::method(member, args, result, f, UNPRIVILEGED)
}

const MANAGER_ENTRIES: &[VtableEntry<Manager, Object>] = &[
    transfer("ImportTar", IMPORT_ARGS, method_import_tar_or_raw),
    transfer("ImportTarEx", IMPORT_EX_ARGS, method_import_tar_or_raw),
    transfer("ImportRaw", IMPORT_ARGS, method_import_tar_or_raw),
    transfer("ImportRawEx", IMPORT_EX_ARGS, method_import_tar_or_raw),
    transfer("ImportFileSystem", IMPORT_ARGS, method_import_fs),
    transfer("ImportFileSystemEx", IMPORT_EX_ARGS, method_import_fs),
    transfer("ExportTar", EXPORT_ARGS, method_export_tar_or_raw),
    transfer("ExportTarEx", EXPORT_EX_ARGS, method_export_tar_or_raw),
    transfer("ExportRaw", EXPORT_ARGS, method_export_tar_or_raw),
    transfer("ExportRawEx", EXPORT_EX_ARGS, method_export_tar_or_raw),
    transfer("PullTar", PULL_ARGS, method_pull_tar_or_raw_or_oci),
    transfer("PullTarEx", PULL_EX_ARGS, method_pull_tar_or_raw_or_oci),
    transfer("PullRaw", PULL_ARGS, method_pull_tar_or_raw_or_oci),
    transfer("PullRawEx", PULL_EX_ARGS, method_pull_tar_or_raw_or_oci),
    transfer("PullOci", PULL_OCI_ARGS, method_pull_tar_or_raw_or_oci),
    method(
        "ListTransfers",
        &[],
        &[("a(usssdo)", "transfers")],
        method_list_transfers,
    ),
    method(
        "ListTransfersEx",
        LIST_ARGS,
        &[("a(ussssdo)", "transfers")],
        method_list_transfers,
    ),
    method(
        "CancelTransfer",
        &[("u", "transfer_id")],
        &[],
        method_cancel_transfer,
    ),
    method(
        "ListImages",
        LIST_ARGS,
        &[("a(ssssbtttttt)", "images")],
        method_list_images,
    ),
    Vtable::signal("TransferNew", TRANSFER_RESULT, 0),
    Vtable::signal(
        "TransferRemoved",
        &[
            ("u", "transfer_id"),
            ("o", "transfer_path"),
            ("s", "result"),
        ],
        0,
    ),
];
static MANAGER_VTABLE: Vtable<Manager, Object> = Vtable::new(0, MANAGER_ENTRIES);

pub const MANAGER_OBJECT: BusObjectImplementation<Manager, Object> = BusObjectImplementation {
    vtables: &[&MANAGER_VTABLE],
    children: &[TRANSFER_OBJECT],
    ..BusObjectImplementation::new(
        "/org/freedesktop/import1",
        "org.freedesktop.import1.Manager",
    )
};
