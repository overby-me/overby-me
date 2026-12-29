//! `io.systemd.MachineImage`

use std::fs::File;
use std::io::BufReader;

use sd_basic::errno::errno_is_not_supported;
use sd_basic::os_util::{ImageClass, image_name_is_valid};
use sd_basic::{Errno, Result, log_debug_errno};
use sd_bus::BusResult;
use sd_machine_shared::discover_image::{
    Image, image_clone, image_read_only, image_remove, image_set_limit, image_set_pool_limit,
    image_setup_pool,
};
use sd_varlink::dispatch_table;
use sd_varlink::json::{
    self, Builder, DispatchField, DispatchFlags, MANDATORY, Value, VariantType,
};

use crate::image::{
    ImageCleanPoolMode, clean_pool_read_first_entry, clean_pool_read_next_entry,
    image_clean_pool_operation,
};
use crate::image_dbus::{file_size_valid_or_infinity, fork_image_operation};
use crate::machine_varlink::{MethodFlags, vl_verify};
use crate::machined::{Link, Manager};
use crate::machined_core::{manager_acquire_image, rename_image_and_update_cache};
use crate::operation::{OPERATIONS_MAX, Operation, OperationReply, operation_attach_varlink_reply};

pub const NO_SUCH_IMAGE: &str = "io.systemd.MachineImage.NoSuchImage";
const TOO_MANY_OPERATIONS: &str = "io.systemd.MachineImage.TooManyOperations";
const NOT_SUPPORTED: &str = "io.systemd.MachineImage.NotSupported";

const MANAGE_IMAGES: &str = "org.freedesktop.machine1.manage-images";

struct ImageUpdateParameters {
    name: Option<String>,
    new_name: Option<String>,
    read_only: Option<bool>,
    limit: u64,
}

impl Default for ImageUpdateParameters {
    fn default() -> Self {
        Self {
            name: None,
            new_name: None,
            read_only: None,
            limit: u64::MAX,
        }
    }
}

/// Finds the image, and replies if there is none.
fn acquire<'a>(m: &'a mut Manager, link: &Link, name: &str) -> Result<&'a mut Image> {
    match manager_acquire_image(m, name) {
        Err(Errno::ENOENT) => Err(crate::machine_varlink::error(link, NO_SUCH_IMAGE)),
        r => r,
    }
}

fn check_name<'a>(link: &Link, field: &str, name: Option<&'a str>) -> Result<&'a str> {
    name.filter(|n| image_name_is_valid(n))
        .ok_or_else(|| crate::machine_varlink::invalid_parameter(link, field))
}

pub fn vl_method_update_image(
    m: &mut Manager,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    const TABLE: &[DispatchField<ImageUpdateParameters>] = dispatch_table! { ImageUpdateParameters;
        "name", VariantType::String, json::dispatch_string, name, MANDATORY;
        "newName", VariantType::String, json::dispatch_string, new_name, 0;
        "readOnly", VariantType::Boolean, json::dispatch_tristate, read_only, 0;
        "limit", _, json::dispatch_uint64, limit, 0;
        "allowInteractiveAuthentication", VariantType::Boolean;
    };
    let mut p = ImageUpdateParameters::default();
    link.dispatch(parameters, TABLE, &mut p)?;
    let mut name = check_name(link, "name", p.name.as_deref())?;
    if p.new_name.is_some() {
        check_name(link, "newName", p.new_name.as_deref())?;
    }

    acquire(m, link, name)?;
    if !vl_verify(
        m,
        link,
        MANAGE_IMAGES,
        &[("image", name), ("verb", "update")],
        None,
    )? {
        return Ok(());
    }

    if let Some(new_name) = &p.new_name {
        rename_image_and_update_cache(m, name, new_name)
            .map_err(|e| log_debug_errno!(e, "Failed to rename image"))?;
        name = new_name;
    }
    // Both are tried, and the first error is the one to report.
    let scope = m.runtime_scope;
    let image = manager_acquire_image(m, name)?;
    let mut r = Ok(());
    if let Some(b) = p.read_only {
        r = r.and(
            image_read_only(image, b, scope)
                .map_err(|e| log_debug_errno!(e, "Failed to toggle image read only, ignoring")),
        );
    }
    if p.limit != u64::MAX {
        let r2 = image_set_limit(image, p.limit)
            .map_err(|e| log_debug_errno!(e, "Failed to set image limit, ignoring"));
        r = r.and(r2);
    }
    r?;
    link.reply(())
}

pub fn vl_method_clone_image(
    m: &mut Manager,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    const TABLE: &[DispatchField<ImageUpdateParameters>] = dispatch_table! { ImageUpdateParameters;
        "name", VariantType::String, json::dispatch_string, name, MANDATORY;
        "newName", VariantType::String, json::dispatch_string, new_name, MANDATORY;
        "readOnly", VariantType::Boolean, json::dispatch_tristate, read_only, 0;
        "allowInteractiveAuthentication", VariantType::Boolean;
    };
    if m.operations.len() >= OPERATIONS_MAX {
        return link.error(TOO_MANY_OPERATIONS, Value::NULL);
    }
    let mut p = ImageUpdateParameters::default();
    link.dispatch(parameters, TABLE, &mut p)?;
    let name = check_name(link, "name", p.name.as_deref())?;
    let new_name = check_name(link, "newName", p.new_name.as_deref())?;

    let image = acquire(m, link, name)?.clone();
    let details = [
        ("image", image.name.as_str()),
        ("verb", "clone"),
        ("new_name", new_name),
    ];
    if !vl_verify(m, link, MANAGE_IMAGES, &details, None)? {
        return Ok(());
    }
    let read_only = p.read_only == Some(true);
    let op = fork_image_operation(m, "(sd-imgclone)", |scope| {
        image_clone(&image, new_name, read_only, scope)
    })
    .map_err(|(e, what)| log_debug_errno!(e, "{what}"))?;
    operation_attach_varlink_reply(m, op, link);
    Ok(())
}

pub fn vl_method_remove_image(
    m: &mut Manager,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    const TABLE: &[DispatchField<ImageUpdateParameters>] = dispatch_table! { ImageUpdateParameters;
        "name", VariantType::String, json::dispatch_string, name, MANDATORY;
        "allowInteractiveAuthentication", VariantType::Boolean;
    };
    if m.operations.len() >= OPERATIONS_MAX {
        return link.error(TOO_MANY_OPERATIONS, Value::NULL);
    }
    let mut p = ImageUpdateParameters::default();
    link.dispatch(parameters, TABLE, &mut p)?;
    let name = check_name(link, "name", p.name.as_deref())?;

    let image = acquire(m, link, name)?.clone();
    if !vl_verify(
        m,
        link,
        MANAGE_IMAGES,
        &[("image", &image.name), ("verb", "remove")],
        None,
    )? {
        return Ok(());
    }
    let op = fork_image_operation(m, "(sd-imgrm)", |scope| image_remove(&image, scope))
        .map_err(|(e, what)| log_debug_errno!(e, "{what}"))?;
    operation_attach_varlink_reply(m, op, link);
    Ok(())
}

pub fn vl_method_set_pool_limit(
    m: &mut Manager,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    const TABLE: &[DispatchField<ImageUpdateParameters>] = dispatch_table! { ImageUpdateParameters;
        "limit", _, json::dispatch_uint64, limit, MANDATORY;
        "allowInteractiveAuthentication", VariantType::Boolean;
    };
    let mut p = ImageUpdateParameters::default();
    link.dispatch(parameters, TABLE, &mut p)?;
    if !file_size_valid_or_infinity(p.limit) {
        return link.error_invalid_parameter_name("limit");
    }
    if !vl_verify(m, link, MANAGE_IMAGES, &[("verb", "set_pool_limit")], None)? {
        return Ok(());
    }
    image_setup_pool(m.runtime_scope, ImageClass::Machine, true, true)?;
    match image_set_pool_limit(m.runtime_scope, ImageClass::Machine, p.limit) {
        Err(e) if errno_is_not_supported(e) => link.error(NOT_SUPPORTED, Value::NULL),
        Err(e) => Err(e),
        Ok(()) => link.reply(()),
    }
}

fn clean_pool_done_internal(
    link: &Link,
    file: &mut BufReader<File>,
    child_error: Result,
) -> Result {
    clean_pool_read_first_entry(file, child_error)
        .map_err(|e| log_debug_errno!(e.errno(), "Failed to read first entry from tmp file"))?;
    let entry = |(name, usage): &(String, u64)| {
        Builder::new()
            .string("name", name.as_str())
            .unsigned_not_equal("usageExclusive", *usage, u64::MAX)
    };
    let mut previous: Option<(String, u64)> = None;
    while let Some(next) = clean_pool_read_next_entry(file)
        .map_err(|e| log_debug_errno!(e, "Failed to read next entry from tmp file"))?
    {
        if let Some(previous) = previous.replace(next) {
            link.notify(entry(&previous))?;
        }
    }
    match previous {
        Some(last) => link.reply(entry(&last)),
        None => link.error(NO_SUCH_IMAGE, Value::NULL),
    }
}

fn clean_pool_done(_: &mut Manager, operation: &mut Operation, child_error: Result) -> BusResult {
    let (Some(OperationReply::Varlink(link)), Some(fd)) =
        (&operation.reply, operation.extra_fd.take())
    else {
        return Ok(());
    };
    if let Err(e) = clean_pool_done_internal(link, &mut BufReader::new(File::from(fd)), child_error)
        && let Err(e) = link.error_errno(e)
    {
        log_debug_errno!(e, "Failed to reply to varlink request, ignoring");
    }
    Ok(())
}

fn dispatch_mode(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    mode: &mut Option<ImageCleanPoolMode>,
) -> Result {
    json::dispatch_enum(name, v, flags, mode, ImageCleanPoolMode::from_string)
}

pub fn vl_method_clean_pool(
    m: &mut Manager,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    #[derive(Default)]
    struct Parameters {
        mode: Option<ImageCleanPoolMode>,
    }
    const TABLE: &[DispatchField<Parameters>] = dispatch_table! { Parameters;
        "mode", VariantType::String, dispatch_mode, mode, MANDATORY;
        "allowInteractiveAuthentication", VariantType::Boolean;
    };
    if m.operations.len() >= OPERATIONS_MAX {
        return link.error(TOO_MANY_OPERATIONS, Value::NULL);
    }
    let mut p = Parameters::default();
    link.dispatch(parameters, TABLE, &mut p)?;
    let mode = p.mode.ok_or(Errno::EINVAL)?;
    if !vl_verify(
        m,
        link,
        MANAGE_IMAGES,
        &[("mode", mode.as_str()), ("verb", "clean_pool")],
        None,
    )? {
        return Ok(());
    }
    let op = image_clean_pool_operation(m, mode)
        .map_err(|e| log_debug_errno!(e, "Failed to clean pool of images"))?;
    operation_attach_varlink_reply(m, op, link);
    m.operations[&op].done = Some(clean_pool_done);
    Ok(())
}
