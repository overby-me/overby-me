//! What every server has: `org.varlink.service`, and the errors of `io.systemd`.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr;
use std::sync::OnceLock;

use super::{
    ERROR_INTERFACE_NOT_FOUND, sd_varlink, sd_varlink_dispatch, varlink_error, varlink_reply,
};
use crate::sd_json::{
    CResult, EINVAL, MANDATORY, Ptr, STRING, Variant, code, new_array_strv, object,
    sd_json_dispatch, sd_json_dispatch_const_string, sd_json_dispatch_field,
};
use crate::sd_varlink_idl::{sd_varlink_idl_format, sd_varlink_idl_parse, sd_varlink_interface};

const IO_SYSTEMD: &CStr = c"interface io.systemd

# Local error if a Varlink connection is disconnected (this never crosses the wire and is synthesized locally only).
error Disconnected()

# A method call time-out has been reached (also synthesized locally, does not cross wire)
error TimedOut()

# Some form of protocol error (also synthesized locally, does not cross wire)
error Protocol()

# A generic Linux system error (\"errno\"s).
error System(
\t# The origin of this system error, typically 'linux' to indicate Linux error numbers.
\torigin: ?string,
\t# The Linux error name, i.e. ENOENT, EHWPOISON or similar.
\terrnoName: ?string,
\t# The numeric Linux error number. Typically the name is preferable, if specified.
\terrno: ?int
)
";

const ORG_VARLINK_SERVICE: &CStr = c"# General Varlink service interface
interface org.varlink.service

# Get service meta information
method GetInfo() -> (
\t# String identifying the vendor of this service
\tvendor: string,
\t# String identifying the product implementing this service
\tproduct: string,
\t# Version string of this product
\tversion: string,
\t# Web URL pointing to additional information about this service
\turl: string,
\t# List of interfaces implemented by this service
\tinterfaces: []string
)

# Get description of an implemented interface in Varlink IDL format
method GetInterfaceDescription(
\t# Name of interface to query interface description of
\tinterface: string
) -> (
\t# Interface description in Varlink IDL format
\tdescription: string
)

# Error returned if a method is called on an unknown interface
error InterfaceNotFound(
\t# Name of interface that was called but does not exist
\tinterface: string
)

# Error returned if an unknown method is called on an known interface
error MethodNotFound(
\t# Name of method that was called but does not exist
\tmethod: string
)

# Error returned if a method is called that is known but not implemented
error MethodNotImplemented(
\t# Name of method that was called but is not implemented
\tmethod: string
)

# Error returned if a method is called with an invalid parameter
error InvalidParameter(
\t# Name of the invalid parameter
\tparameter: string
)

# General permission error
error PermissionDenied()

# A method was called with the 'more' flag off, but it may only be called with the flag turned on
error ExpectedMore()
";

struct Interfaces([*mut sd_varlink_interface; 2]);

// SAFETY: they are never changed, and never freed.
unsafe impl Send for Interfaces {}
// SAFETY: likewise.
unsafe impl Sync for Interfaces {}

/// Those that each server starts with.
pub(super) fn interfaces() -> [*const sd_varlink_interface; 2] {
    static INTERFACES: OnceLock<Interfaces> = OnceLock::new();
    let parse = |text: &CStr| {
        let mut interface = ptr::null_mut();
        let none = ptr::null_mut();
        // SAFETY: a C string and a place for the result.
        let r = unsafe { sd_varlink_idl_parse(text.as_ptr(), none, none, &raw mut interface) };
        assert!(r >= 0, "an interface of our own is not valid");
        interface
    };
    INTERFACES
        .get_or_init(|| Interfaces([parse(IO_SYSTEMD), parse(ORG_VARLINK_SERVICE)]))
        .0
        .map(<*mut _>::cast_const)
}

unsafe fn reply_info(v: *mut sd_varlink) -> CResult<c_int> {
    let server = &*(*v).server;
    let text = |s: Option<&CString>| Variant::string(s.map_or(c"", CString::as_c_str));
    let [vendor, product, version, url] = &server.info;
    let (vendor, product) = (text(vendor.as_ref())?, text(product.as_ref())?);
    let (version, url) = (text(version.as_ref())?, text(url.as_ref())?);
    let mut names: Vec<*mut c_char> = server
        .interface_names()
        .map(|name| name.as_ptr().cast_mut())
        .collect();
    names.push(ptr::null_mut());
    let interfaces = new_array_strv(names.as_ptr())?;
    let parameters = object(&[
        (c"vendor", vendor.as_ptr()),
        (c"product", product.as_ptr()),
        (c"version", version.as_ptr()),
        (c"url", url.as_ptr()),
        (c"interfaces", interfaces.as_ptr()),
    ])?;
    varlink_reply(v, parameters.as_ptr())
}

pub(super) unsafe extern "C" fn get_info(
    v: *mut sd_varlink,
    parameters: Ptr,
    _flags: i64,
    _userdata: *mut c_void,
) -> c_int {
    let r = sd_varlink_dispatch(v, parameters, ptr::null(), ptr::null_mut());
    if r != 0 {
        return r;
    }
    code(reply_info(v))
}

unsafe fn reply_description(v: *mut sd_varlink, name: &CStr) -> CResult<c_int> {
    let Some(interface) = (*(*v).server).interface(name) else {
        let name = Variant::string(name)?;
        let parameters = object(&[(c"interface", name.as_ptr())])?;
        return Ok(varlink_error(
            v,
            ERROR_INTERFACE_NOT_FOUND,
            parameters.as_ptr(),
        ));
    };
    let mut text = ptr::null_mut();
    let r = sd_varlink_idl_format(interface, &raw mut text);
    if r < 0 {
        return Err(r);
    }
    let description = Variant::string(CStr::from_ptr(text));
    libc::free(text.cast());
    let parameters = object(&[(c"description", description?.as_ptr())])?;
    varlink_reply(v, parameters.as_ptr())
}

pub(super) unsafe extern "C" fn get_interface_description(
    v: *mut sd_varlink,
    parameters: Ptr,
    _flags: i64,
    _userdata: *mut c_void,
) -> c_int {
    let table = [
        sd_json_dispatch_field::new(
            c"interface",
            STRING,
            Some(sd_json_dispatch_const_string),
            MANDATORY,
        ),
        sd_json_dispatch_field::END,
    ];
    let mut name: *const c_char = ptr::null();
    let r = sd_json_dispatch(parameters, table.as_ptr(), 0, (&raw mut name).cast());
    if r < 0 {
        return r;
    }
    if name.is_null() {
        return EINVAL;
    }
    code(reply_description(v, CStr::from_ptr(name)))
}
