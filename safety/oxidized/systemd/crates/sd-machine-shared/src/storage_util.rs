//! `src/shared/storage-util.c`: volumes of storage providers.

use std::os::fd::OwnedFd;

use sd_basic::path_lookup::runtime_directory_generic;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::string_util::{StringSafeFlags, string_is_safe};
use sd_basic::{Errno, Result};
use sd_varlink::json::{
    self, Builder, DispatchField, DispatchFlags, MANDATORY, Value, VariantType,
};
use sd_varlink::{Varlink, dispatch_table, error_to_errno};

use crate::machine_util::BindVolume;

sd_basic::string_table! {
    /// As the kernel calls types of inodes.
    pub enum VolumeType { Blk = "blk", Reg = "reg", Dir = "dir" }
}

sd_basic::string_table! {
    pub enum CreateMode { Any = "any", New = "new", Open = "open" }
}

pub fn json_dispatch_volume_type(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    t: &mut Option<VolumeType>,
) -> Result {
    json::dispatch_enum(name, v, flags, t, VolumeType::from_string)
}

pub fn json_dispatch_create_mode(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    m: &mut Option<CreateMode>,
) -> Result {
    json::dispatch_enum(name, v, flags, m, CreateMode::from_string)
}

pub fn storage_volume_name_is_valid(n: &str) -> bool {
    string_is_safe(n, StringSafeFlags::empty())
}

pub fn storage_template_name_is_valid(n: &str) -> bool {
    string_is_safe(n, StringSafeFlags::empty())
}

pub fn storage_provider_name_is_valid(n: &str) -> bool {
    string_is_safe(n, StringSafeFlags::FILENAME)
}

#[derive(Debug)]
pub struct StorageAcquireReply {
    pub fd: OwnedFd,
    pub type_: VolumeType,
    pub read_only: Option<bool>,
    /// `u32::MAX` if not known, like `base_gid`.
    pub base_uid: libc::uid_t,
    pub base_gid: libc::gid_t,
}

/// Why a volume cannot be had. The second member is the error the provider replied with.
pub type StorageError = (Errno, Option<String>);

pub fn storage_acquire_volume(
    scope: RuntimeScope,
    bv: &BindVolume,
    allow_interactive_auth: bool,
) -> std::result::Result<StorageAcquireReply, StorageError> {
    struct Parsed {
        fd: i32,
        type_: Option<VolumeType>,
        read_only: Option<bool>,
        base_uid: u32,
        base_gid: u32,
    }
    const TABLE: &[DispatchField<Parsed>] = dispatch_table! { Parsed;
        "fileDescriptorIndex", _, json::dispatch_int32, fd, MANDATORY;
        "readOnly", VariantType::Boolean, json::dispatch_tristate, read_only, 0;
        "type", VariantType::String, json_dispatch_volume_type, type_, MANDATORY;
        "baseUID", _, json::dispatch_uid_gid, base_uid, 0;
        "baseGID", _, json::dispatch_uid_gid, base_gid, 0;
    };

    // It must not lead out of the directory.
    if !storage_provider_name_is_valid(&bv.provider) {
        return Err((Errno::EINVAL, None));
    }
    let local = |e: Errno| (e, None);
    let directory =
        runtime_directory_generic(scope, "systemd/io.systemd.StorageProvider").map_err(local)?;
    let mut link =
        Varlink::connect_address(&format!("{directory}/{}", bv.provider)).map_err(local)?;
    link.set_allow_fd_passing_input(true).map_err(local)?;

    let mut parameters = Builder::new().string("name", bv.volume.as_str());
    if let Some(mode) = bv.create_mode {
        parameters = parameters.string("createMode", mode.as_str());
    }
    parameters = parameters
        .string_non_empty("template", bv.template.as_deref())
        .tristate_non_null("readOnly", bv.read_only.and_then(|r| r.to_tristate()));
    if let Some(t) = bv.request_as {
        parameters = parameters.string("requestAs", t.as_str());
    }
    parameters = parameters
        .unsigned_not_equal("createSizeBytes", bv.create_size_bytes, u64::MAX)
        .boolean("allowInteractiveAuthentication", allow_interactive_auth);

    let mut reply = link
        .call_full("io.systemd.StorageProvider.Acquire", parameters)
        .map_err(local)?;
    if let Some(error) = reply.error_id {
        let errno = match error_to_errno(&error, &reply.parameters) {
            Errno::EBADR => Errno::EPROTO,
            e => e,
        };
        return Err((errno, Some(error)));
    }

    let mut p = Parsed {
        fd: -1,
        type_: None,
        read_only: None,
        base_uid: u32::MAX,
        base_gid: u32::MAX,
    };
    json::dispatch(
        &reply.parameters,
        TABLE,
        DispatchFlags::ALLOW_EXTENSIONS,
        &mut p,
    )
    .map_err(|e| local(e.errno))?;
    let (Ok(index), Some(type_)) = (usize::try_from(p.fd), p.type_) else {
        return Err((Errno::EBADMSG, None));
    };
    Ok(StorageAcquireReply {
        fd: reply.take_fd(index).map_err(local)?,
        type_,
        read_only: p.read_only,
        base_uid: p.base_uid,
        base_gid: p.base_gid,
    })
}
