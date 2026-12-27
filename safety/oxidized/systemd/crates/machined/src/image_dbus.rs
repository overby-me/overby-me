//! `org.freedesktop.machine1.Image`, and what the manager has to do with images.

use std::fs::File;
use std::io::BufReader;
use std::os::fd::AsFd;

use nix::fcntl::OFlag;
use sd_basic::bus_label::{bus_label_escape, bus_label_unescape};
use sd_basic::errno::errno_is_not_supported;
use sd_basic::id128::Id128;
use sd_basic::image_policy::IMAGE_POLICY_CONTAINER;
use sd_basic::os_util::{ImageClass, image_name_is_valid};
use sd_basic::process_util::{ForkFlags, ForkResult, pidref_safe_fork, report_errno_and_exit};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::{Errno, Result, log_debug_errno};
use sd_bus::bus_objects::{ObjectContext, SD_BUS_VTABLE_UNPRIVILEGED as UNPRIVILEGED, VtableEntry};
use sd_bus::bus_type::SD_BUS_TYPE_ARRAY;
use sd_bus::bus_util::bus_reply_pair_array;
use sd_bus::names::{BUS_ERROR_NO_SUCH_IMAGE, SD_BUS_ERROR_LIMITS_EXCEEDED};
use sd_bus::{BusResult, Error, Message, ObjectPath, Vtable};
use sd_daemon_shared::bus_object::BusObjectImplementation;
use sd_machine_shared::discover_image::{
    Image, image_clone, image_discover, image_exists, image_get_pool_limit, image_get_pool_path,
    image_get_pool_usage, image_is_read_only, image_read_metadata, image_read_only, image_remove,
    image_set_limit, image_set_pool_limit, image_setup_pool,
};

use crate::image::{
    ImageCleanPoolMode, clean_pool_read_first_entry, clean_pool_read_next_entry,
    image_clean_pool_operation,
};
use crate::machine_dbus::{errnof, invalid_args, not_supported, verify};
use crate::machined::{Manager, Object};
use crate::machined_core::{manager_acquire_image, rename_image_and_update_cache, strv_pairs};
use crate::operation::{
    OPERATIONS_MAX, Operation, OperationId, OperationReply, operation_attach_bus_reply,
    operation_new,
};

const MANAGE_IMAGES: &str = "org.freedesktop.machine1.manage-images";
const MANAGE_MACHINES: &str = "org.freedesktop.machine1.manage-machines";

pub fn file_size_valid_or_infinity(size: u64) -> bool {
    size == u64::MAX || size >> 63 == 0
}

fn image<'a>(m: &'a mut Manager, o: &Object) -> &'a mut Image {
    match o {
        Object::Image(name) => &mut m.image_cache[name],
        #[expect(
            clippy::unreachable,
            reason = "the table of this interface is registered for these objects only"
        )]
        _ => unreachable!("not an object of an image"),
    }
}

fn check_operations(m: &Manager) -> BusResult {
    if m.operations.len() >= OPERATIONS_MAX {
        return Err(Error::new(
            SD_BUS_ERROR_LIMITS_EXCEEDED,
            "Too many ongoing operations.",
        ));
    }
    Ok(())
}

/// Runs `f` in a child, which replies to the message once it is done.
pub fn fork_image_operation(
    m: &mut Manager,
    name: &str,
    f: impl FnOnce(RuntimeScope) -> Result,
) -> std::result::Result<OperationId, (Errno, &'static str)> {
    let (errno_read, errno_write) = nix::unistd::pipe2(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK)
        .map_err(|e| (e, "Failed to create pipe"))?;
    let child = match pidref_safe_fork(name, ForkFlags::RESET_SIGNALS)
        .map_err(|e| (e, "Failed to fork()"))?
    {
        ForkResult::Parent(child) => child,
        ForkResult::Child(_) => {
            drop(errno_read);
            report_errno_and_exit(errno_write.as_fd(), f(m.runtime_scope))
        }
    };
    drop(errno_write);
    operation_new(m, None, child, errno_read).map_err(|e| (e, "Failed to create operation"))
}

fn bus_image_method_remove(m: &mut Manager, o: &Object, message: &Message) -> BusResult {
    check_operations(m)?;
    let i = image(m, o).clone();
    if !verify(
        m,
        message,
        MANAGE_IMAGES,
        &[("image", &i.name), ("verb", "remove")],
        None,
    )? {
        return Ok(());
    }
    let op = fork_image_operation(m, "(sd-imgrm)", |scope| image_remove(&i, scope))
        .map_err(|(e, what)| errnof(e, what))?;
    operation_attach_bus_reply(m, op, message);
    Ok(())
}

fn check_name(name: &str) -> BusResult {
    if !image_name_is_valid(name) {
        return Err(invalid_args(format!("Image name '{name}' is invalid.")));
    }
    Ok(())
}

fn bus_image_method_rename(m: &mut Manager, o: &Object, message: &Message) -> BusResult {
    let new_name: &str = message.read()?;
    check_name(new_name)?;
    let name = image(m, o).name.clone();
    let details = [
        ("image", name.as_str()),
        ("verb", "rename"),
        ("new_name", new_name),
    ];
    if !verify(m, message, MANAGE_IMAGES, &details, None)? {
        return Ok(());
    }
    rename_image_and_update_cache(m, &name, new_name)
        .map_err(|e| errnof(e, "Failed to rename image"))?;
    Ok(message.reply_method_return(&())?)
}

fn bus_image_method_clone(m: &mut Manager, o: &Object, message: &Message) -> BusResult {
    check_operations(m)?;
    let (new_name, read_only): (&str, bool) = message.read_args()?;
    check_name(new_name)?;
    let i = image(m, o).clone();
    let details = [
        ("image", i.name.as_str()),
        ("verb", "clone"),
        ("new_name", new_name),
    ];
    if !verify(m, message, MANAGE_IMAGES, &details, None)? {
        return Ok(());
    }
    let op = fork_image_operation(m, "(sd-imgclone)", |scope| {
        image_clone(&i, new_name, read_only, scope)
    })
    .map_err(|(e, what)| errnof(e, what))?;
    operation_attach_bus_reply(m, op, message);
    Ok(())
}

fn bus_image_method_mark_read_only(m: &mut Manager, o: &Object, message: &Message) -> BusResult {
    let read_only: bool = message.read()?;
    let name = image(m, o).name.clone();
    let one_zero = if read_only { "1" } else { "0" };
    let details = [
        ("image", name.as_str()),
        ("verb", "mark_read_only"),
        ("read_only", one_zero),
    ];
    if !verify(m, message, MANAGE_IMAGES, &details, None)? {
        return Ok(());
    }
    let scope = m.runtime_scope;
    image_read_only(image(m, o), read_only, scope)?;
    Ok(message.reply_method_return(&())?)
}

fn read_limit(message: &Message) -> BusResult<u64> {
    let limit: u64 = message.read()?;
    if !file_size_valid_or_infinity(limit) {
        return Err(invalid_args("New limit out of range"));
    }
    Ok(limit)
}

fn bus_image_method_set_limit(m: &mut Manager, o: &Object, message: &Message) -> BusResult {
    let limit = read_limit(message)?;
    let name = image(m, o).name.clone();
    if !verify(
        m,
        message,
        MANAGE_IMAGES,
        &[("machine", &name), ("verb", "set_limit")],
        None,
    )? {
        return Ok(());
    }
    image_set_limit(image(m, o), limit)?;
    Ok(message.reply_method_return(&())?)
}

fn image_with_metadata<'a>(m: &'a mut Manager, o: &Object) -> BusResult<&'a Image> {
    let scope = m.runtime_scope;
    let i = image(m, o);
    if !i.metadata_valid {
        image_read_metadata(i, None, Some(&IMAGE_POLICY_CONTAINER), scope)
            .map_err(|e| errnof(e, "Failed to read image metadata"))?;
    }
    Ok(i)
}

fn bus_image_method_get_hostname(m: &mut Manager, o: &Object, message: &Message) -> BusResult {
    let i = image_with_metadata(m, o)?;
    Ok(message.reply_method_return(&(&i.hostname,))?)
}

fn bus_image_method_get_machine_id(m: &mut Manager, o: &Object, message: &Message) -> BusResult {
    let i = image_with_metadata(m, o)?;
    let id: &[u8] = if i.machine_id == Id128::NULL {
        &[]
    } else {
        &i.machine_id.bytes
    };
    Ok(message.reply_method_return(&(id.to_vec(),))?)
}

fn reply_pairs(message: &Message, l: &[String]) -> BusResult {
    Ok(bus_reply_pair_array(message, &strv_pairs(l))?)
}

fn bus_image_method_get_machine_info(m: &mut Manager, o: &Object, message: &Message) -> BusResult {
    reply_pairs(message, &image_with_metadata(m, o)?.machine_info)
}

fn bus_image_method_get_os_release(m: &mut Manager, o: &Object, message: &Message) -> BusResult {
    reply_pairs(message, &image_with_metadata(m, o)?.os_release)
}

const IMAGE_PREFIX: &str = "/org/freedesktop/machine1/image/";

fn image_object_find(m: &mut Manager, c: &ObjectContext<'_>) -> BusResult<Option<Object>> {
    let Some(p) = c.path.strip_prefix(IMAGE_PREFIX) else {
        return Ok(None);
    };
    let name = bus_label_unescape(p);
    match manager_acquire_image(m, &name) {
        Err(Errno::ENOENT) => Ok(None),
        Err(e) => Err(e.into()),
        Ok(_) => Ok(Some(Object::Image(name))),
    }
}

fn image_bus_path(name: &str) -> String {
    format!("{IMAGE_PREFIX}{}", bus_label_escape(name))
}

fn image_node_enumerator(m: &mut Manager, _: &ObjectContext<'_>) -> BusResult<Vec<String>> {
    let images = image_discover(Some(m.runtime_scope), ImageClass::Machine, None)?;
    Ok(images.values().map(|i| image_bus_path(&i.name)).collect())
}

macro_rules! property {
    ($name:literal, $signature:literal, |$image:ident| $value:expr) => {
        Vtable::property(
            $name,
            $signature,
            |m, o, reply| {
                let $image = &*image(m, o);
                Ok(reply.append(&$value)?)
            },
            0,
        )
    };
}

const IMAGE_ENTRIES: &[VtableEntry<Manager, Object>] = &[
    property!("Name", "s", |i| i.name),
    property!("Path", "s", |i| i.path),
    property!("Type", "s", |i| *i.image_type.as_str()),
    property!("ReadOnly", "b", |i| image_is_read_only(i)),
    property!("CreationTimestamp", "t", |i| i.crtime),
    property!("ModificationTimestamp", "t", |i| i.mtime),
    property!("Usage", "t", |i| i.usage),
    property!("Limit", "t", |i| i.limit),
    property!("UsageExclusive", "t", |i| i.usage_exclusive),
    property!("LimitExclusive", "t", |i| i.limit_exclusive),
    Vtable::method("Remove", &[], &[], bus_image_method_remove, UNPRIVILEGED),
    Vtable::method(
        "Rename",
        &[("s", "")],
        &[],
        bus_image_method_rename,
        UNPRIVILEGED,
    ),
    Vtable::method(
        "Clone",
        &[("sb", "")],
        &[],
        bus_image_method_clone,
        UNPRIVILEGED,
    ),
    Vtable::method(
        "MarkReadOnly",
        &[("b", "")],
        &[],
        bus_image_method_mark_read_only,
        UNPRIVILEGED,
    ),
    Vtable::method(
        "SetLimit",
        &[("t", "")],
        &[],
        bus_image_method_set_limit,
        UNPRIVILEGED,
    ),
    Vtable::method(
        "GetHostname",
        &[],
        &[("s", "")],
        bus_image_method_get_hostname,
        UNPRIVILEGED,
    ),
    Vtable::method(
        "GetMachineID",
        &[],
        &[("ay", "")],
        bus_image_method_get_machine_id,
        UNPRIVILEGED,
    ),
    Vtable::method(
        "GetMachineInfo",
        &[],
        &[("a{ss}", "")],
        bus_image_method_get_machine_info,
        UNPRIVILEGED,
    ),
    Vtable::method(
        "GetOSRelease",
        &[],
        &[("a{ss}", "")],
        bus_image_method_get_os_release,
        UNPRIVILEGED,
    ),
];

static IMAGE_VTABLE: Vtable<Manager, Object> = Vtable::new(0, IMAGE_ENTRIES);

pub const IMAGE_OBJECT: BusObjectImplementation<Manager, Object> = BusObjectImplementation {
    fallback_vtables: &[(&IMAGE_VTABLE, image_object_find)],
    node_enumerator: Some(image_node_enumerator),
    ..BusObjectImplementation::new(
        "/org/freedesktop/machine1/image",
        "org.freedesktop.machine1.Image",
    )
};

// Methods of the manager, from machined-dbus.c

pub fn property_get_pool_path(m: &mut Manager, _: &Object, reply: &mut Message) -> BusResult {
    let path = image_get_pool_path(m.runtime_scope, ImageClass::Machine).unwrap_or_default();
    Ok(reply.append(&path)?)
}

pub fn property_get_pool_usage(m: &mut Manager, _: &Object, reply: &mut Message) -> BusResult {
    let usage = image_get_pool_usage(m.runtime_scope, ImageClass::Machine).unwrap_or(u64::MAX);
    Ok(reply.append(&usage)?)
}

pub fn property_get_pool_limit(m: &mut Manager, _: &Object, reply: &mut Message) -> BusResult {
    let limit = image_get_pool_limit(m.runtime_scope, ImageClass::Machine).unwrap_or(u64::MAX);
    Ok(reply.append(&limit)?)
}

fn no_such_image(name: &str) -> Error {
    Error::new(BUS_ERROR_NO_SUCH_IMAGE, format!("No image '{name}' known"))
}

pub fn method_get_image(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    let name: &str = message.read()?;
    if !image_exists(Some(m.runtime_scope), ImageClass::Machine, name, None)? {
        return Err(no_such_image(name));
    }
    Ok(message.reply_method_return(&(ObjectPath::new(image_bus_path(name)),))?)
}

pub fn method_list_images(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    let images = image_discover(Some(m.runtime_scope), ImageClass::Machine, None)?;
    let mut reply = message.new_method_return()?;
    reply.with_container(SD_BUS_TYPE_ARRAY, "(ssbttto)", |reply| {
        images.values().try_for_each(|i| {
            reply.append(&(
                i.name.as_str(),
                i.image_type.as_str(),
                image_is_read_only(i),
                i.crtime,
                i.mtime,
                i.usage,
                ObjectPath::new(image_bus_path(&i.name)),
            ))
        })
    })?;
    Ok(reply.send()?)
}

fn redirect_method_to_image(
    m: &mut Manager,
    message: &Message,
    method: fn(&mut Manager, &Object, &Message) -> BusResult,
) -> BusResult {
    let name: &str = message.read()?;
    check_name(name)?;
    manager_acquire_image(m, name).map_err(|e| match e {
        Errno::ENOENT => no_such_image(name),
        e => e.into(),
    })?;
    method(m, &Object::Image(name.to_owned()), message)
}

macro_rules! to_image {
    ($($name:ident = $method:ident;)*) => {$(
        pub fn $name(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
            redirect_method_to_image(m, message, $method)
        }
    )*};
}

to_image! {
    method_remove_image = bus_image_method_remove;
    method_rename_image = bus_image_method_rename;
    method_clone_image = bus_image_method_clone;
    method_mark_image_read_only = bus_image_method_mark_read_only;
    method_get_image_hostname = bus_image_method_get_hostname;
    method_get_image_machine_id = bus_image_method_get_machine_id;
    method_get_image_machine_info = bus_image_method_get_machine_info;
    method_get_image_os_release = bus_image_method_get_os_release;
    method_set_image_limit = bus_image_method_set_limit;
}

/// Replies with what was removed.
fn clean_pool_done(_: &mut Manager, operation: &mut Operation, child_error: Result) -> BusResult {
    let (Some(OperationReply::Bus(message)), Some(fd)) =
        (&operation.reply, operation.extra_fd.take())
    else {
        return Err(Errno::EBADF.into());
    };
    let mut file = BufReader::new(File::from(fd));
    clean_pool_read_first_entry(&mut file, child_error)?;

    let mut removed = Vec::new();
    while let Some(entry) = clean_pool_read_next_entry(&mut file)? {
        removed.push(entry);
    }
    let mut reply = message.new_method_return()?;
    reply.append(&removed)?;
    Ok(reply.send()?)
}

pub fn method_clean_pool(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    check_operations(m)?;
    let mm: &str = message.read()?;
    let mode = ImageCleanPoolMode::from_string(mm)
        .ok_or_else(|| invalid_args(format!("Unknown mode '{mm}'.")))?;
    if !verify(
        m,
        message,
        MANAGE_MACHINES,
        &[("verb", "clean_pool"), ("mode", mm)],
        None,
    )? {
        return Ok(());
    }
    let op = image_clean_pool_operation(m, mode)
        .map_err(|e| log_debug_errno!(e, "Failed to clean pool of images"))?;
    operation_attach_bus_reply(m, op, message);
    m.operations[&op].done = Some(clean_pool_done);
    Ok(())
}

pub fn method_set_pool_limit(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    let limit = read_limit(message)?;
    if !verify(
        m,
        message,
        MANAGE_MACHINES,
        &[("verb", "set_pool_limit")],
        None,
    )? {
        return Ok(());
    }
    image_setup_pool(m.runtime_scope, ImageClass::Machine, true, true)
        .map_err(|e| errnof(e, "Failed to set up machine pool"))?;
    image_set_pool_limit(m.runtime_scope, ImageClass::Machine, limit).map_err(|e| {
        if errno_is_not_supported(e) {
            not_supported("Quota is only supported on btrfs.")
        } else {
            errnof(e, "Failed to adjust quota limit")
        }
    })?;
    Ok(message.reply_method_return(&())?)
}
