//! `src/shared/resolve-varlink-util.c`: replies and errors of `io.systemd.Resolve`, for its clients.
//!
//! The functions are for tables of [`sd_varlink::json::dispatch`], like the ones there.

use std::net::IpAddr;

use sd_basic::{Errno, Result};
use sd_varlink::dispatch_table;
use sd_varlink::json::{
    self, DispatchField, DispatchFlags, MANDATORY, NULLABLE, RELAX, Value, VariantType,
};

/// The parameters of an error. What is not known is `None`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolveError {
    pub rcode: Option<i32>,
    pub ede_rcode: Option<i32>,
    pub ede_msg: Option<String>,
    pub query_string: Option<String>,
    pub result: Option<String>,
}

/// Fields nobody here knows are fine.
fn dispatch_object<T: Default>(
    v: &Value,
    table: &[DispatchField<T>],
    flags: DispatchFlags,
) -> Result<T> {
    let mut t = T::default();
    json::dispatch(v, table, flags | DispatchFlags::ALLOW_EXTENSIONS, &mut t)?;
    Ok(t)
}

/// An element of a list, which is as strict about the fields as whoever has the list.
fn dispatch_element<T: Default>(
    v: &Value,
    table: &[DispatchField<T>],
    flags: DispatchFlags,
) -> Result<T> {
    let mut t = T::default();
    json::dispatch(v, table, flags - DispatchFlags::MANDATORY, &mut t)?;
    Ok(t)
}

fn dispatch_list<T>(
    v: &Value,
    target: &mut Vec<T>,
    dispatch: impl Fn(&Value) -> Result<T>,
) -> Result {
    let elements = v.as_array().map(Vec::as_slice).unwrap_or_default();
    *target = elements.iter().map(dispatch).collect::<Result<_>>()?;
    Ok(())
}

/// Null and negative numbers are `None`.
fn dispatch_rcode(name: &str, v: &Value, flags: DispatchFlags, rcode: &mut Option<i32>) -> Result {
    json::dispatch_optional(json::dispatch_int32)(name, v, flags, rcode)?;
    *rcode = rcode.filter(|r| *r >= 0);
    Ok(())
}

/// For strings that are never null, because they are mandatory and only a string will do.
fn dispatch_name(name: &str, v: &Value, flags: DispatchFlags, s: &mut String) -> Result {
    let mut o = None;
    json::dispatch_string(name, v, flags, &mut o)?;
    *s = o.unwrap_or_default();
    Ok(())
}

pub fn dispatch_resolve_error(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    error: &mut ResolveError,
) -> Result {
    const TABLE: &[DispatchField<ResolveError>] = dispatch_table! { ResolveError;
        "rcode", _, dispatch_rcode, rcode, 0;
        "extendedDNSErrorCode", _, dispatch_rcode, ede_rcode, 0;
        "extendedDNSErrorMessage", VariantType::String, json::dispatch_string, ede_msg, 0;
        "queryString", VariantType::String, json::dispatch_string, query_string, 0;
        "result", VariantType::String, json::dispatch_string, result, 0;
    };
    *error = dispatch_object(v, TABLE, flags)?;
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedAddress {
    pub ifindex: i32,
    pub address: IpAddr,
}

fn dispatch_resolved_address_array(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    addresses: &mut Vec<ResolvedAddress>,
) -> Result {
    #[derive(Default)]
    struct Fields {
        ifindex: i32,
        family: i32,
        address: Option<IpAddr>,
    }
    const TABLE: &[DispatchField<Fields>] = dispatch_table! { Fields;
        "ifindex", _, json::dispatch_ifindex, ifindex, RELAX;
        "family", _, json::dispatch_address_family, family, MANDATORY;
        "address", _, json::dispatch_in_addr_data, address, MANDATORY;
    };
    dispatch_list(v, addresses, |v| {
        let f = dispatch_element(v, TABLE, flags)?;
        match (f.family, f.address) {
            (libc::AF_INET, Some(address @ IpAddr::V4(_)))
            | (libc::AF_INET6, Some(address @ IpAddr::V6(_))) => Ok(ResolvedAddress {
                ifindex: f.ifindex,
                address,
            }),
            _ => {
                json::json_log(
                    flags,
                    format_args!("'{name}' address and family are inconsistent."),
                );
                Err(Errno::EINVAL)
            }
        }
    })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolveHostnameReply {
    pub name: String,
    pub flags: u64,
    pub addresses: Vec<ResolvedAddress>,
}

pub fn dispatch_resolve_hostname_reply(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    reply: &mut ResolveHostnameReply,
) -> Result {
    const TABLE: &[DispatchField<ResolveHostnameReply>] = dispatch_table! { ResolveHostnameReply;
        "name", VariantType::String, dispatch_name, name, MANDATORY;
        "flags", _, json::dispatch_uint64, flags, MANDATORY;
        "addresses", VariantType::Array, dispatch_resolved_address_array, addresses, MANDATORY;
    };
    *reply = dispatch_object(v, TABLE, flags)?;
    Ok(())
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolvedName {
    pub ifindex: i32,
    pub name: String,
}

fn dispatch_resolved_name_array(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    names: &mut Vec<ResolvedName>,
) -> Result {
    const TABLE: &[DispatchField<ResolvedName>] = dispatch_table! { ResolvedName;
        "ifindex", _, json::dispatch_ifindex, ifindex, RELAX;
        "name", VariantType::String, dispatch_name, name, MANDATORY;
    };
    dispatch_list(v, names, |v| dispatch_element(v, TABLE, flags))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolveAddressReply {
    pub flags: u64,
    pub names: Vec<ResolvedName>,
}

pub fn dispatch_resolve_address_reply(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    reply: &mut ResolveAddressReply,
) -> Result {
    const TABLE: &[DispatchField<ResolveAddressReply>] = dispatch_table! { ResolveAddressReply;
        "flags", _, json::dispatch_uint64, flags, MANDATORY;
        "names", VariantType::Array, dispatch_resolved_name_array, names, MANDATORY;
    };
    *reply = dispatch_object(v, TABLE, flags)?;
    Ok(())
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolvedRecord {
    pub ifindex: i32,
    pub raw: Vec<u8>,
}

fn dispatch_resolved_record_array(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    records: &mut Vec<ResolvedRecord>,
) -> Result {
    const TABLE: &[DispatchField<ResolvedRecord>] = dispatch_table! { ResolvedRecord;
        "ifindex", _, json::dispatch_ifindex, ifindex, RELAX;
        "raw", _, json::dispatch_unbase64, raw, MANDATORY;
        "rr", _;
    };
    dispatch_list(v, records, |v| dispatch_element(v, TABLE, flags))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolveRecordReply {
    pub flags: u64,
    pub records: Vec<ResolvedRecord>,
}

pub fn dispatch_resolve_record_reply(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    reply: &mut ResolveRecordReply,
) -> Result {
    const TABLE: &[DispatchField<ResolveRecordReply>] = dispatch_table! { ResolveRecordReply;
        "flags", _, json::dispatch_uint64, flags, MANDATORY;
        "rrs", VariantType::Array, dispatch_resolved_record_array, records, MANDATORY;
    };
    *reply = dispatch_object(v, TABLE, flags)?;
    Ok(())
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolvedService {
    pub priority: u16,
    pub weight: u16,
    pub port: u16,
    pub hostname: String,
    pub canonical_name: Option<String>,
    pub addresses: Vec<ResolvedAddress>,
}

fn dispatch_resolved_service_array(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    services: &mut Vec<ResolvedService>,
) -> Result {
    const TABLE: &[DispatchField<ResolvedService>] = dispatch_table! { ResolvedService;
        "priority", _, json::dispatch_uint16, priority, MANDATORY;
        "weight", _, json::dispatch_uint16, weight, MANDATORY;
        "port", _, json::dispatch_uint16, port, MANDATORY;
        "hostname", VariantType::String, dispatch_name, hostname, MANDATORY;
        "canonicalName", VariantType::String, json::dispatch_string, canonical_name, NULLABLE;
        "addresses", VariantType::Array, dispatch_resolved_address_array, addresses, NULLABLE;
    };
    dispatch_list(v, services, |v| dispatch_element(v, TABLE, flags))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolvedCanonical {
    pub name: Option<String>,
    pub type_: String,
    pub domain: String,
}

fn dispatch_resolved_canonical(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    canonical: &mut ResolvedCanonical,
) -> Result {
    const TABLE: &[DispatchField<ResolvedCanonical>] = dispatch_table! { ResolvedCanonical;
        "name", VariantType::String, json::dispatch_string, name, NULLABLE;
        "type", VariantType::String, dispatch_name, type_, MANDATORY;
        "domain", VariantType::String, dispatch_name, domain, MANDATORY;
    };
    *canonical = dispatch_element(v, TABLE, flags)?;
    Ok(())
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolveServiceReply {
    pub services: Vec<ResolvedService>,
    pub txt: Vec<String>,
    pub canonical: ResolvedCanonical,
    pub flags: u64,
}

pub fn dispatch_resolve_service_reply(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    reply: &mut ResolveServiceReply,
) -> Result {
    const TABLE: &[DispatchField<ResolveServiceReply>] = dispatch_table! { ResolveServiceReply;
        "services", VariantType::Array, dispatch_resolved_service_array, services, MANDATORY;
        "txt", VariantType::Array, json::dispatch_strv, txt, NULLABLE;
        "canonical", VariantType::Object, dispatch_resolved_canonical, canonical, MANDATORY;
        "flags", _, json::dispatch_uint64, flags, MANDATORY;
    };
    *reply = dispatch_object(v, TABLE, flags)?;
    Ok(())
}

#[cfg(test)]
#[path = "tests/resolve_varlink_util.rs"]
mod tests;
