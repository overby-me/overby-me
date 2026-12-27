//! src/portable/portabled-image-bus.c: the methods of images, which the manager has as well for an image by name or path.

use std::io::Read;
use std::os::fd::AsFd;

use nix::fcntl::OFlag;
use nix::unistd::pipe2;
use sd_basic::errno::strerror;
use sd_basic::fd_util::fd_reopen;
use sd_basic::image_policy::IMAGE_POLICY_SERVICE;
use sd_basic::os_util::{ImageClass, image_name_is_valid};
use sd_basic::path_util::{path_equal_filename, path_is_normalized};
use sd_basic::process_util::{ForkFlags, ForkResult, pidref_safe_fork, report_errno_and_exit};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::{Errno, Result};
use sd_bus::bus_internal::{bus_path_decode, bus_path_encode};
use sd_bus::bus_objects::{
    ObjectContext, SD_BUS_VTABLE_HIDDEN as HIDDEN, SD_BUS_VTABLE_UNPRIVILEGED as UNPRIVILEGED,
};
use sd_bus::bus_util::bus_reply_pair_array;
use sd_bus::names::{
    BUS_ERROR_BAD_PORTABLE_IMAGE_TYPE, BUS_ERROR_NO_SUCH_PORTABLE_IMAGE, SD_BUS_ERROR_INVALID_ARGS,
    SD_BUS_ERROR_LIMITS_EXCEEDED,
};
use sd_bus::{BusResult, Error, Message, Vtable};
use sd_daemon_shared::bus_object::BusObjectImplementation;
use sd_daemon_shared::bus_polkit::bus_verify_polkit_async;
use sd_machine_shared::discover_image::{
    Image, image_find, image_from_path, image_is_read_only, image_read_metadata, image_read_only,
    image_remove, image_set_limit,
};

use crate::portable::{
    PortableChange, PortableFlags, PortableMetadata, PortableState, UnitFiles, portable_attach,
    portable_detach, portable_extract, portable_get_state, portable_metadata_to_sorted,
    portable_profile_validate,
};
use crate::portabled_bus::{reply_portable_changes, reply_portable_changes_pair};
use crate::portabled_image::{
    manager_image_cache_add, manager_image_cache_discover, manager_image_cache_get,
};
use crate::portabled_operation::{OPERATIONS_MAX, operation_new};
use crate::{CachedImage, Manager, Object};

const IMAGE_PATH: &str = "/org/freedesktop/portable1/image";

const POLKIT_INSPECT: &str = "org.freedesktop.portable1.inspect-images";
pub const POLKIT_ATTACH: &str = "org.freedesktop.portable1.attach-images";
pub const POLKIT_MANAGE: &str = "org.freedesktop.portable1.manage-images";

/// Whether a call is about an image by name or path, or about an image object.
#[derive(Clone, Copy)]
pub enum ImageRef<'a> {
    Name(&'a str),
    Image(&'a CachedImage),
}

/// Images that are named by a path are not necessarily where images are supposed to be. So that nobody can have us open
/// arbitrary files these need authentication, even for what everybody may do with others. And they are no objects on the bus.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ImageAcquireMode {
    /// By name without authentication, never by path.
    RefuseByPath,
    /// By name without authentication, by path with.
    AuthenticateByPath,
    AuthenticateAll,
}

pub fn invalid_args(message: impl Into<String>) -> Error {
    Error::new(SD_BUS_ERROR_INVALID_ARGS, message)
}

/// False if polkit is still to answer. Then the message is dispatched once more. Users may do what they want with their images.
pub fn verify_polkit(m: &mut Manager, message: &Message, action: &str) -> BusResult<bool> {
    if m.runtime_scope == RuntimeScope::User {
        return Ok(true);
    }
    bus_verify_polkit_async(m, message, action, &[])
}

/// `None` as [`verify_polkit`] says.
pub fn bus_image_acquire(
    m: &mut Manager,
    message: Option<&Message>,
    image: ImageRef,
    mode: ImageAcquireMode,
    polkit_action: &str,
) -> BusResult<Option<CachedImage>> {
    let verify = |m: &mut Manager| match message {
        Some(message) => verify_polkit(m, message, polkit_action),
        None => Err(Errno::EINVAL.into()),
    };
    if mode == ImageAcquireMode::AuthenticateAll && !verify(m)? {
        return Ok(None);
    }
    let name_or_path = match image {
        ImageRef::Image(image) => return Ok(Some(image.clone())),
        ImageRef::Name(name) => name,
    };
    if let Some(cached) = manager_image_cache_get(m, name_or_path) {
        return Ok(Some(cached));
    }

    let r = if image_name_is_valid(name_or_path) {
        match image_find(
            Some(m.runtime_scope),
            ImageClass::Portable,
            name_or_path,
            None,
        ) {
            Err(Errno::ENOENT) => {
                let message = format!("No image '{name_or_path}' found.");
                return Err(Error::new(BUS_ERROR_NO_SUCH_PORTABLE_IMAGE, message));
            }
            r => r,
        }
    } else {
        if mode == ImageAcquireMode::RefuseByPath {
            return Err(invalid_args(format!(
                "Expected image name, not path in place of '{name_or_path}'."
            )));
        }
        if !name_or_path.starts_with('/') {
            return Err(invalid_args(format!(
                "Image name '{name_or_path}' is not valid or not a valid path."
            )));
        }
        if !path_is_normalized(name_or_path) {
            return Err(invalid_args(format!(
                "Image path '{name_or_path}' is not normalized."
            )));
        }
        if mode == ImageAcquireMode::AuthenticateByPath && !verify(m)? {
            return Ok(None);
        }
        image_from_path(name_or_path)
    };
    let loaded = r.map_err(|e| match e {
        Errno::EMEDIUMTYPE => Error::new(
            BUS_ERROR_BAD_PORTABLE_IMAGE_TYPE,
            format!(
                "Type of image '{name_or_path}' not recognized; supported image types are directories/btrfs subvolumes, block devices, and raw disk image files with suffix '.raw'."
            ),
        ),
        e => e.into(),
    })?;
    Ok(Some(manager_image_cache_add(m, loaded)?))
}

fn has_member(message: &Message, members: &[&str]) -> bool {
    message.member().is_some_and(|m| members.contains(&m))
}

fn read_strings(message: &Message) -> Result<Vec<String>> {
    Ok(message
        .read_strv()?
        .into_iter()
        .map(str::to_owned)
        .collect())
}

fn invalid_flags(flags: u64) -> Error {
    invalid_args(format!("Invalid 'flags' parameter '{flags}'"))
}

/// The flags of the methods with extensions.
pub fn read_flags(message: &Message) -> BusResult<PortableFlags> {
    let input_flags: u64 = message.read()?;
    PortableFlags::from_bits(input_flags)
        .filter(|f| PortableFlags::MASK_PUBLIC.contains(*f))
        .ok_or_else(|| invalid_flags(input_flags))
}

/// The one flag of the others.
pub fn read_runtime(message: &Message) -> BusResult<PortableFlags> {
    let runtime: bool = message.read()?;
    Ok(if runtime {
        PortableFlags::RUNTIME
    } else {
        PortableFlags::empty()
    })
}

/// Extensions and flags, of which there are none yet.
pub fn read_state_arguments(message: &Message) -> BusResult<Vec<String>> {
    let extension_images = read_strings(message)?;
    let input_flags: u64 = message.read()?;
    if input_flags != 0 {
        return Err(invalid_flags(input_flags));
    }
    Ok(extension_images)
}

/// Extensions and flags, or whether it is about the runtime directories.
pub fn read_detach_arguments(
    message: &Message,
    with_extensions: bool,
) -> BusResult<(Vec<String>, PortableFlags)> {
    if with_extensions {
        Ok((read_strings(message)?, read_flags(message)?))
    } else {
        Ok((Vec::new(), read_runtime(message)?))
    }
}

pub fn bus_image_common_get_os_release(
    m: &mut Manager,
    message: &Message,
    image: ImageRef,
) -> BusResult {
    let Some(image) = bus_image_acquire(
        m,
        Some(message),
        image,
        ImageAcquireMode::AuthenticateByPath,
        POLKIT_INSPECT,
    )?
    else {
        return Ok(());
    };
    let mut image = image.borrow_mut();
    if !image.metadata_valid {
        image_read_metadata(
            &mut image,
            None,
            Some(&IMAGE_POLICY_SERVICE),
            m.runtime_scope,
        )
        .map_err(|e| {
            Error::from_errno(e, format!("Failed to read image metadata: {}", strerror(e)))
        })?;
    }
    let pairs: Vec<(&str, &str)> = image
        .os_release
        .as_chunks()
        .0
        .iter()
        .map(|[k, v]| (k.as_str(), v.as_str()))
        .collect();
    Ok(bus_reply_pair_array(message, &pairs)?)
}

fn append_fd(reply: &mut Message, d: &PortableMetadata) -> Result {
    let fd = fd_reopen(d.fd.as_fd(), OFlag::O_RDONLY | OFlag::O_CLOEXEC)?;
    let mut buf = Vec::new();
    std::fs::File::from(fd)
        .read_to_end(&mut buf)
        .map_err(|e| sd_basic::errno::errno_of(&e))?;
    reply.append_array(b'y', &buf)
}

fn append_files<'a>(
    reply: &mut Message,
    files: impl Iterator<Item = (&'a str, &'a PortableMetadata)>,
) -> Result {
    reply.open_container(b'a', "{say}")?;
    for (name, d) in files {
        reply.open_container(b'e', "say")?;
        reply.append_string(name)?;
        append_fd(reply, d)?;
        reply.close_container()?;
    }
    reply.close_container()
}

pub fn bus_image_common_get_metadata(
    m: &mut Manager,
    message: &Message,
    image: ImageRef,
) -> BusResult {
    let have_exti = has_member(
        message,
        &[
            "GetImageMetadataWithExtensions",
            "GetMetadataWithExtensions",
        ],
    );
    let extension_images = if have_exti {
        read_strings(message)?
    } else {
        Vec::new()
    };
    let matches = read_strings(message)?;
    let flags = if have_exti {
        read_flags(message)?
    } else {
        PortableFlags::empty()
    };

    // An image is mounted by root to look into it, so extensions that are named by a path are authenticated like the image.
    let mode = if extension_images.iter().all(|i| image_name_is_valid(i)) {
        ImageAcquireMode::AuthenticateByPath
    } else {
        ImageAcquireMode::AuthenticateAll
    };
    let Some(image) = bus_image_acquire(m, Some(message), image, mode, POLKIT_INSPECT)? else {
        return Ok(());
    };
    let path = image.borrow().path.clone();
    let x = portable_extract(
        m.runtime_scope,
        &path,
        &matches,
        &extension_images,
        None,
        flags,
    )?;

    let mut reply = message.new_method_return()?;
    reply.append_string(&path)?;
    append_fd(&mut reply, &x.os_release)?;
    if have_exti {
        let releases = &x.extension_releases as &UnitFiles;
        append_files(
            &mut reply,
            releases
                .values()
                .map(|r| (r.image_path.as_deref().unwrap_or_default(), r)),
        )?;
    }
    let sorted = portable_metadata_to_sorted(&x.unit_files);
    append_files(&mut reply, sorted.into_iter().map(|u| (u.name.as_str(), u)))?;
    Ok(reply.send()?)
}

fn bus_image_method_get_state(m: &mut Manager, o: &Object, message: &Message) -> BusResult {
    let with_extensions = has_member(message, &["GetStateWithExtensions"]);
    let extension_images = if with_extensions {
        read_state_arguments(message)?
    } else {
        Vec::new()
    };
    let path = object_image(o)?.borrow().path.clone();
    let bus = message.bus().ok_or(Errno::ENOTCONN)?;
    let state = portable_get_state(
        m.runtime_scope,
        &bus,
        &path,
        &extension_images,
        PortableFlags::empty(),
    )?;
    Ok(message.reply_method_return(&(state.as_str(),))?)
}

struct AttachArguments {
    extension_images: Vec<String>,
    matches: Vec<String>,
    profile: String,
    flags: PortableFlags,
}

fn read_attach_arguments(message: &Message, with_extensions: bool) -> BusResult<AttachArguments> {
    let extension_images = if with_extensions {
        read_strings(message)?
    } else {
        Vec::new()
    };
    let matches = read_strings(message)?;
    let profile: String = message.read()?;
    let copy_mode: &str;
    let mut flags;
    if with_extensions {
        copy_mode = message.read()?;
        flags = read_flags(message)?;
    } else {
        flags = read_runtime(message)?;
        copy_mode = message.read()?;
    }
    flags |= match copy_mode {
        "symlink" => PortableFlags::PREFER_SYMLINK,
        "copy" => PortableFlags::PREFER_COPY,
        "mixed" => PortableFlags::MIXED_COPY_LINK,
        "" => PortableFlags::empty(),
        _ => return Err(invalid_args(format!("Unknown copy mode '{copy_mode}'"))),
    };
    Ok(AttachArguments {
        extension_images,
        matches,
        profile,
        flags,
    })
}

pub fn bus_image_common_attach(m: &mut Manager, message: &Message, image: ImageRef) -> BusResult {
    let with_extensions = has_member(
        message,
        &["AttachImageWithExtensions", "AttachWithExtensions"],
    );
    let a = read_attach_arguments(message, with_extensions)?;
    let Some(image) = bus_image_acquire(
        m,
        Some(message),
        image,
        ImageAcquireMode::AuthenticateAll,
        POLKIT_ATTACH,
    )?
    else {
        return Ok(());
    };
    let path = image.borrow().path.clone();
    let bus = message.bus().ok_or(Errno::ENOTCONN)?;
    let mut changes = Vec::new();
    portable_attach(
        m.runtime_scope,
        &bus,
        &path,
        &a.matches,
        &a.profile,
        &a.extension_images,
        None,
        a.flags,
        &mut changes,
    )?;
    Ok(reply_portable_changes(message, &changes)?)
}

fn bus_image_method_detach(m: &mut Manager, o: &Object, message: &Message) -> BusResult {
    let (extension_images, flags) =
        read_detach_arguments(message, has_member(message, &["DetachWithExtensions"]))?;
    if !verify_polkit(m, message, POLKIT_ATTACH)? {
        return Ok(());
    }
    let path = object_image(o)?.borrow().path.clone();
    let bus = message.bus().ok_or(Errno::ENOTCONN)?;
    let mut changes = Vec::new();
    portable_detach(
        m.runtime_scope,
        &bus,
        &path,
        &extension_images,
        flags,
        &mut changes,
    )?;
    Ok(reply_portable_changes(message, &changes)?)
}

pub fn bus_image_common_remove(m: &mut Manager, message: &Message, image: ImageRef) -> BusResult {
    if m.operations.len() >= OPERATIONS_MAX {
        return Err(Error::new(
            SD_BUS_ERROR_LIMITS_EXCEEDED,
            "Too many ongoing operations.",
        ));
    }
    let Some(image) = bus_image_acquire(
        m,
        Some(message),
        image,
        ImageAcquireMode::AuthenticateAll,
        POLKIT_MANAGE,
    )?
    else {
        return Ok(());
    };
    let image = image.borrow();
    let bus = message.bus().ok_or(Errno::ENOTCONN)?;
    let state = portable_get_state(
        m.runtime_scope,
        &bus,
        &image.path,
        &[],
        PortableFlags::empty(),
    )?;
    if state != PortableState::Detached {
        let message = format!("Image '{}' is not detached, refusing.", image.path);
        return Err(Error::from_errno(Errno::EBUSY, message));
    }

    let (errno_receiver, errno_sender) = pipe2(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK)
        .map_err(|e| Error::from_errno(e, format!("Failed to create pipe: {}", strerror(e))))?;
    let child = match pidref_safe_fork("(sd-imgrm)", ForkFlags::RESET_SIGNALS)
        .map_err(|e| Error::from_errno(e, format!("Failed to fork(): {}", strerror(e))))?
    {
        ForkResult::Child(_) => {
            drop(errno_receiver);
            let r = image_remove(&image, m.runtime_scope);
            report_errno_and_exit(errno_sender.as_fd(), r)
        }
        ForkResult::Parent(child) => child,
    };
    drop(errno_sender);
    Ok(operation_new(m, child, message, errno_receiver)?)
}

/// What was detached and not attached again.
fn normalize_portable_changes(
    attached: &[PortableChange],
    detached: Vec<PortableChange>,
) -> Vec<PortableChange> {
    detached
        .into_iter()
        .filter(|d| {
            !attached
                .iter()
                .any(|a| path_equal_filename(&d.path, &a.path))
        })
        .collect()
}

pub fn bus_image_common_reattach(m: &mut Manager, message: &Message, image: ImageRef) -> BusResult {
    let with_extensions = has_member(
        message,
        &["ReattachImageWithExtensions", "ReattachWithExtensions"],
    );
    let mut a = read_attach_arguments(message, with_extensions)?;
    a.flags |= PortableFlags::REATTACH;
    let Some(image) = bus_image_acquire(
        m,
        Some(message),
        image,
        ImageAcquireMode::AuthenticateAll,
        POLKIT_ATTACH,
    )?
    else {
        return Ok(());
    };

    // portable_attach() would notice as well, but only when the image is detached already.
    portable_profile_validate(m.runtime_scope, &a.profile)?;

    let path = image.borrow().path.clone();
    let bus = message.bus().ok_or(Errno::ENOTCONN)?;
    let (mut detached, mut attached) = (Vec::new(), Vec::new());
    portable_detach(
        m.runtime_scope,
        &bus,
        &path,
        &a.extension_images,
        a.flags,
        &mut detached,
    )?;
    portable_attach(
        m.runtime_scope,
        &bus,
        &path,
        &a.matches,
        &a.profile,
        &a.extension_images,
        None,
        a.flags,
        &mut attached,
    )?;

    // The caller is to stop the units that are gone, and to restart the others.
    let gone = normalize_portable_changes(&attached, detached);
    Ok(reply_portable_changes_pair(message, &gone, &attached)?)
}

pub fn bus_image_common_mark_read_only(
    m: &mut Manager,
    message: &Message,
    image: ImageRef,
) -> BusResult {
    let read_only: bool = message.read()?;
    let Some(image) = bus_image_acquire(
        m,
        Some(message),
        image,
        ImageAcquireMode::AuthenticateAll,
        POLKIT_MANAGE,
    )?
    else {
        return Ok(());
    };
    image_read_only(&mut image.borrow_mut(), read_only, m.runtime_scope)?;
    Ok(message.reply_method_return(&())?)
}

/// `FILE_SIZE_VALID_OR_INFINITY()`
pub fn read_limit(message: &Message) -> BusResult<u64> {
    let limit: u64 = message.read()?;
    if limit > i64::MAX as u64 && limit != u64::MAX {
        return Err(invalid_args("New limit out of range"));
    }
    Ok(limit)
}

pub fn bus_image_common_set_limit(
    m: &mut Manager,
    message: &Message,
    image: ImageRef,
) -> BusResult {
    let limit = read_limit(message)?;
    let Some(image) = bus_image_acquire(
        m,
        Some(message),
        image,
        ImageAcquireMode::AuthenticateAll,
        POLKIT_MANAGE,
    )?
    else {
        return Ok(());
    };
    image_set_limit(&mut image.borrow_mut(), limit)?;
    Ok(message.reply_method_return(&())?)
}

/// Never fails, since [`IMAGE_VTABLE`] is only used for images.
fn object_image(o: &Object) -> Result<&CachedImage> {
    o.as_ref().ok_or(Errno::ENXIO)
}

macro_rules! method {
    ($common:expr) => {
        |m, o, message| $common(m, message, ImageRef::Image(object_image(o)?))
    };
}
macro_rules! property {
    ($image:ident => $value:expr) => {
        |_, o, reply| {
            let $image = &*object_image(o)?.borrow();
            Ok(reply.append(&$value)?)
        }
    };
}

const CHANGES: &[(&str, &str)] = &[("a(sss)", "changes")];
const CHANGES_PAIR: &[(&str, &str)] =
    &[("a(sss)", "changes_removed"), ("a(sss)", "changes_updated")];
const ATTACH_ARGS: &[(&str, &str)] = &[
    ("as", "matches"),
    ("s", "profile"),
    ("b", "runtime"),
    ("s", "copy_mode"),
];
const ATTACH_WITH_EXTENSIONS_ARGS: &[(&str, &str)] = &[
    ("as", "extensions"),
    ("as", "matches"),
    ("s", "profile"),
    ("s", "copy_mode"),
    ("t", "flags"),
];

static IMAGE_VTABLE: Vtable<Manager, Object> = Vtable::new(
    0,
    &[
        Vtable::property("Name", "s", property!(i => i.name), 0),
        Vtable::property("Path", "s", property!(i => i.path), 0),
        Vtable::property("Type", "s", property!(i => i.image_type.as_str()), 0),
        Vtable::property("ReadOnly", "b", property!(i => image_is_read_only(i)), 0),
        Vtable::property("CreationTimestamp", "t", property!(i => i.crtime), 0),
        Vtable::property("ModificationTimestamp", "t", property!(i => i.mtime), 0),
        Vtable::property("Usage", "t", property!(i => i.usage), 0),
        Vtable::property("Limit", "t", property!(i => i.limit), 0),
        Vtable::property("UsageExclusive", "t", property!(i => i.usage_exclusive), 0),
        Vtable::property("LimitExclusive", "t", property!(i => i.limit_exclusive), 0),
        Vtable::method(
            "GetOSRelease",
            &[],
            &[("a{ss}", "os_release")],
            method!(bus_image_common_get_os_release),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "GetMetadata",
            &[("as", "matches")],
            &[("s", "image"), ("ay", "os_release"), ("a{say}", "units")],
            method!(bus_image_common_get_metadata),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "GetMetadataWithExtensions",
            &[("as", "extensions"), ("as", "matches"), ("t", "flags")],
            &[
                ("s", "image"),
                ("ay", "os_release"),
                ("a{say}", "extensions"),
                ("a{say}", "units"),
            ],
            method!(bus_image_common_get_metadata),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "GetState",
            &[],
            &[("s", "state")],
            bus_image_method_get_state,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "GetStateWithExtensions",
            &[("as", "extensions"), ("t", "flags")],
            &[("s", "state")],
            bus_image_method_get_state,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "Attach",
            ATTACH_ARGS,
            CHANGES,
            method!(bus_image_common_attach),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "AttachWithExtensions",
            ATTACH_WITH_EXTENSIONS_ARGS,
            CHANGES,
            method!(bus_image_common_attach),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "Detach",
            &[("b", "runtime")],
            CHANGES,
            bus_image_method_detach,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "DetachWithExtensions",
            &[("as", "extensions"), ("t", "flags")],
            CHANGES,
            bus_image_method_detach,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "Reattach",
            ATTACH_ARGS,
            CHANGES_PAIR,
            method!(bus_image_common_reattach),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "ReattachWithExtensions",
            ATTACH_WITH_EXTENSIONS_ARGS,
            CHANGES_PAIR,
            method!(bus_image_common_reattach),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "Remove",
            &[],
            &[],
            method!(bus_image_common_remove),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "MarkReadOnly",
            &[("b", "read_only")],
            &[],
            method!(bus_image_common_mark_read_only),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetLimit",
            &[("t", "limit")],
            &[],
            method!(bus_image_common_set_limit),
            UNPRIVILEGED,
        ),
        // Deprecated, as the name is misspelt.
        Vtable::method(
            "ReattacheWithExtensions",
            ATTACH_WITH_EXTENSIONS_ARGS,
            CHANGES_PAIR,
            method!(bus_image_common_reattach),
            UNPRIVILEGED | HIDDEN,
        ),
    ],
);

pub fn bus_image_path(image: &Image) -> Result<String> {
    if !image.discoverable {
        return Err(Errno::EINVAL);
    }
    bus_path_encode(IMAGE_PATH, &image.name)
}

fn bus_image_object_find(m: &mut Manager, c: &ObjectContext<'_>) -> BusResult<Option<Object>> {
    let Ok(Some(e)) = bus_path_decode(c.path, IMAGE_PATH) else {
        return Ok(None);
    };
    if e.is_empty() {
        return Ok(None);
    }
    // If there is none the caller gets our error, not the one about unknown objects.
    Ok(bus_image_acquire(
        m,
        c.message,
        ImageRef::Name(&e),
        ImageAcquireMode::RefuseByPath,
        "",
    )?
    .map(Some))
}

fn bus_image_node_enumerator(m: &mut Manager, _: &ObjectContext<'_>) -> BusResult<Vec<String>> {
    let images = manager_image_cache_discover(m)?;
    Ok(images.iter().map(bus_image_path).collect::<Result<_>>()?)
}

pub const IMAGE_OBJECT: BusObjectImplementation<Manager, Object> = BusObjectImplementation {
    fallback_vtables: &[(&IMAGE_VTABLE, bus_image_object_find)],
    node_enumerator: Some(bus_image_node_enumerator),
    ..BusObjectImplementation::new(IMAGE_PATH, "org.freedesktop.portable1.Image")
};
