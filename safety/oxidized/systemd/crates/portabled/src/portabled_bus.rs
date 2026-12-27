//! src/portable/portabled-bus.c: the manager on the bus.

use sd_basic::errno::{errno_is_not_supported, strerror};
use sd_basic::log::LOG_DEBUG;
use sd_basic::os_util::ImageClass;
use sd_basic::{Errno, Result, log_full_errno_field};
use sd_bus::bus_objects::SD_BUS_VTABLE_UNPRIVILEGED as UNPRIVILEGED;
use sd_bus::names::SD_BUS_ERROR_NOT_SUPPORTED;
use sd_bus::{BusResult, Error, Message, ObjectPath, Vtable};
use sd_daemon_shared::bus_object::BusObjectImplementation;
use sd_machine_shared::discover_image::{
    image_get_pool_limit, image_get_pool_path, image_get_pool_usage, image_is_read_only,
    image_set_pool_limit,
};

use crate::portable::{
    PortableChange, PortableFlags, portable_detach, portable_get_profiles, portable_get_state,
};
use crate::portabled_image::manager_image_cache_discover;
use crate::portabled_image_bus::{
    IMAGE_OBJECT, ImageAcquireMode, ImageRef, POLKIT_ATTACH, POLKIT_MANAGE, bus_image_acquire,
    bus_image_common_attach, bus_image_common_get_metadata, bus_image_common_get_os_release,
    bus_image_common_mark_read_only, bus_image_common_reattach, bus_image_common_remove,
    bus_image_common_set_limit, bus_image_path, read_detach_arguments, read_limit,
    read_state_arguments, verify_polkit,
};
use crate::{Manager, Object};

fn property_get_pool_path(m: &mut Manager, _: &Object, reply: &mut Message) -> BusResult {
    let dir = image_get_pool_path(m.runtime_scope, ImageClass::Portable).unwrap_or_default();
    Ok(reply.append(&dir)?)
}

fn property_get_pool_usage(m: &mut Manager, _: &Object, reply: &mut Message) -> BusResult {
    Ok(reply
        .append(&image_get_pool_usage(m.runtime_scope, ImageClass::Portable).unwrap_or(u64::MAX))?)
}

fn property_get_pool_limit(m: &mut Manager, _: &Object, reply: &mut Message) -> BusResult {
    Ok(reply
        .append(&image_get_pool_limit(m.runtime_scope, ImageClass::Portable).unwrap_or(u64::MAX))?)
}

fn property_get_profiles(m: &mut Manager, _: &Object, reply: &mut Message) -> BusResult {
    Ok(reply.append(&portable_get_profiles(m.runtime_scope)?)?)
}

fn method_get_image(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    let name: &str = message.read()?;
    let image = bus_image_acquire(
        m,
        Some(message),
        ImageRef::Name(name),
        ImageAcquireMode::RefuseByPath,
        "",
    )?;
    let path = bus_image_path(&image.ok_or(Errno::ENOENT)?.borrow())?;
    Ok(message.reply_method_return(&(ObjectPath(path.into()),))?)
}

fn method_list_images(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    let bus = message.bus().ok_or(Errno::ENOTCONN)?;
    let images = manager_image_cache_discover(m)?;
    let mut reply = message.new_method_return()?;
    reply.open_container(b'a', "(ssbtttso)")?;
    for image in &images {
        let p = bus_image_path(image)?;
        let state = portable_get_state(
            m.runtime_scope,
            &bus,
            &image.path,
            &[],
            PortableFlags::empty(),
        )
        .inspect_err(|e| {
            let message = e.bus_error_message();
            log_full_errno_field!(
                LOG_DEBUG,
                e.errno(),
                "Failed to get state of image '{}', ignoring: {message}",
                image.path
            );
        })
        .ok();
        reply.append(&(
            image.name.as_str(),
            image.image_type.as_str(),
            image_is_read_only(image),
            image.crtime,
            image.mtime,
            image.usage,
            state.map_or("", |s| s.as_str()),
            ObjectPath(p.into()),
        ))?;
    }
    reply.close_container()?;
    Ok(reply.send()?)
}

fn redirect_method_to_image(
    m: &mut Manager,
    message: &Message,
    method: fn(&mut Manager, &Message, ImageRef) -> BusResult,
) -> BusResult {
    let name_or_path: &str = message.read()?;
    method(m, message, ImageRef::Name(name_or_path))
}

fn method_get_image_state(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    let name_or_path: &str = message.read()?;
    let with_extensions = message.member() == Some("GetImageStateWithExtensions");
    let extension_images = if with_extensions {
        read_state_arguments(message)?
    } else {
        Vec::new()
    };
    let bus = message.bus().ok_or(Errno::ENOTCONN)?;
    let state = portable_get_state(
        m.runtime_scope,
        &bus,
        name_or_path,
        &extension_images,
        PortableFlags::empty(),
    )?;
    Ok(message.reply_method_return(&(state.as_str(),))?)
}

/// Not redirected to the image, since somebody may have deleted that before detaching it.
fn method_detach_image(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    let name_or_path: &str = message.read()?;
    let (extension_images, flags) = read_detach_arguments(
        message,
        message.member() == Some("DetachImageWithExtensions"),
    )?;
    if !verify_polkit(m, message, POLKIT_ATTACH)? {
        return Ok(());
    }
    let bus = message.bus().ok_or(Errno::ENOTCONN)?;
    let mut changes = Vec::new();
    portable_detach(
        m.runtime_scope,
        &bus,
        name_or_path,
        &extension_images,
        flags,
        &mut changes,
    )?;
    Ok(reply_portable_changes(message, &changes)?)
}

fn method_set_pool_limit(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    let limit = read_limit(message)?;
    if !verify_polkit(m, message, POLKIT_MANAGE)? {
        return Ok(());
    }
    image_set_pool_limit(m.runtime_scope, ImageClass::Portable, limit).map_err(|e| {
        if errno_is_not_supported(e) {
            Error::new(
                SD_BUS_ERROR_NOT_SUPPORTED,
                "Quota is only supported on btrfs.",
            )
        } else {
            Error::from_errno(e, format!("Failed to adjust quota limit: {}", strerror(e)))
        }
    })?;
    Ok(message.reply_method_return(&())?)
}

macro_rules! redirect {
    ($common:expr) => {
        |m, _, message| redirect_method_to_image(m, message, $common)
    };
}

const CHANGES: &[(&str, &str)] = &[("a(sss)", "changes")];
const CHANGES_PAIR: &[(&str, &str)] =
    &[("a(sss)", "changes_removed"), ("a(sss)", "changes_updated")];
const ATTACH_ARGS: &[(&str, &str)] = &[
    ("s", "image"),
    ("as", "matches"),
    ("s", "profile"),
    ("b", "runtime"),
    ("s", "copy_mode"),
];
const ATTACH_WITH_EXTENSIONS_ARGS: &[(&str, &str)] = &[
    ("s", "image"),
    ("as", "extensions"),
    ("as", "matches"),
    ("s", "profile"),
    ("s", "copy_mode"),
    ("t", "flags"),
];

static MANAGER_VTABLE: Vtable<Manager, Object> = Vtable::new(
    0,
    &[
        Vtable::property("PoolPath", "s", property_get_pool_path, 0),
        Vtable::property("PoolUsage", "t", property_get_pool_usage, 0),
        Vtable::property("PoolLimit", "t", property_get_pool_limit, 0),
        Vtable::property("Profiles", "as", property_get_profiles, 0),
        Vtable::method(
            "GetImage",
            &[("s", "image")],
            &[("o", "object")],
            method_get_image,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "ListImages",
            &[],
            &[("a(ssbtttso)", "images")],
            method_list_images,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "GetImageOSRelease",
            &[("s", "image")],
            &[("a{ss}", "os_release")],
            redirect!(bus_image_common_get_os_release),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "GetImageMetadata",
            &[("s", "image"), ("as", "matches")],
            &[("s", "image"), ("ay", "os_release"), ("a{say}", "units")],
            redirect!(bus_image_common_get_metadata),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "GetImageMetadataWithExtensions",
            &[
                ("s", "image"),
                ("as", "extensions"),
                ("as", "matches"),
                ("t", "flags"),
            ],
            &[
                ("s", "image"),
                ("ay", "os_release"),
                ("a{say}", "extensions"),
                ("a{say}", "units"),
            ],
            redirect!(bus_image_common_get_metadata),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "GetImageState",
            &[("s", "image")],
            &[("s", "state")],
            method_get_image_state,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "GetImageStateWithExtensions",
            &[("s", "image"), ("as", "extensions"), ("t", "flags")],
            &[("s", "state")],
            method_get_image_state,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "AttachImage",
            ATTACH_ARGS,
            CHANGES,
            redirect!(bus_image_common_attach),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "AttachImageWithExtensions",
            ATTACH_WITH_EXTENSIONS_ARGS,
            CHANGES,
            redirect!(bus_image_common_attach),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "DetachImage",
            &[("s", "image"), ("b", "runtime")],
            CHANGES,
            method_detach_image,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "DetachImageWithExtensions",
            &[("s", "image"), ("as", "extensions"), ("t", "flags")],
            CHANGES,
            method_detach_image,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "ReattachImage",
            ATTACH_ARGS,
            CHANGES_PAIR,
            redirect!(bus_image_common_reattach),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "ReattachImageWithExtensions",
            ATTACH_WITH_EXTENSIONS_ARGS,
            CHANGES_PAIR,
            redirect!(bus_image_common_reattach),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "RemoveImage",
            &[("s", "image")],
            &[],
            redirect!(bus_image_common_remove),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "MarkImageReadOnly",
            &[("s", "image"), ("b", "read_only")],
            &[],
            redirect!(bus_image_common_mark_read_only),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetImageLimit",
            &[("s", "image"), ("t", "limit")],
            &[],
            redirect!(bus_image_common_set_limit),
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetPoolLimit",
            &[("t", "limit")],
            &[],
            method_set_pool_limit,
            UNPRIVILEGED,
        ),
    ],
);

pub const MANAGER_OBJECT: BusObjectImplementation<Manager, Object> = BusObjectImplementation {
    vtables: &[&MANAGER_VTABLE],
    children: &[IMAGE_OBJECT],
    ..BusObjectImplementation::new(
        "/org/freedesktop/portable1",
        "org.freedesktop.portable1.Manager",
    )
};

fn reply_portable_compose_message(reply: &mut Message, changes: &[PortableChange]) -> Result {
    let changes: Vec<_> = changes
        .iter()
        .map(|c| {
            (
                c.change_type.as_str(),
                c.path.as_str(),
                c.source.as_deref().unwrap_or_default(),
            )
        })
        .collect();
    reply.append(&changes)
}

pub fn reply_portable_changes(m: &Message, changes: &[PortableChange]) -> Result {
    let mut reply = m.new_method_return()?;
    reply_portable_compose_message(&mut reply, changes)?;
    reply.send()
}

pub fn reply_portable_changes_pair(
    m: &Message,
    first: &[PortableChange],
    second: &[PortableChange],
) -> Result {
    let mut reply = m.new_method_return()?;
    reply_portable_compose_message(&mut reply, first)?;
    reply_portable_compose_message(&mut reply, second)?;
    reply.send()
}
