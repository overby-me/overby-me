//! nss-resolve: the module of glibc's name service switch that asks systemd-resolved.

use std::ffi::{CStr, c_char, c_int};
use std::net::IpAddr;

use sd_basic::env_util::{secure_getenv, secure_getenv_bool};
use sd_basic::{Errno, log_debug_errno, log_debug_errno_field};
use sd_dns::nss_util::{
    Buffer, Failure, GaihAddrtuple, NssStatus, align, check_family, family_of, fill_addrtuples,
    fill_hostent, nss_entrypoint, nss_json_dispatch_flags, octets, read_address, read_name,
    return_addrtuples, write_unless_null,
};
use sd_dns::resolve_varlink_util::{
    ResolveAddressReply, ResolveHostnameReply, ResolvedAddress, dispatch_resolve_address_reply,
    dispatch_resolve_hostname_reply,
};
use sd_dns::resolved_def::*;
use sd_dns::{nss_gethostbyaddr_fallbacks, nss_gethostbyname_fallbacks};
use sd_netlink::netlink_util::rtnl_resolve_interface;
use sd_varlink::json::{Builder, Value};
use sd_varlink::{
    ERROR_DISCONNECTED, ERROR_INTERFACE_NOT_FOUND, ERROR_METHOD_NOT_FOUND,
    ERROR_METHOD_NOT_IMPLEMENTED, ERROR_PROTOCOL, ERROR_TIMEOUT, Varlink,
};

/// Mostly errors of Varlink itself: we were unable to talk to resolved, so another module shall try.
fn error_shall_fallback(error_id: &str) -> bool {
    [
        ERROR_DISCONNECTED,
        ERROR_TIMEOUT,
        ERROR_PROTOCOL,
        ERROR_INTERFACE_NOT_FOUND,
        ERROR_METHOD_NOT_FOUND,
        ERROR_METHOD_NOT_IMPLEMENTED,
    ]
    .contains(&error_id)
}

/// Those that mean a lack of configuration, or problems of the network.
fn error_shall_try_again(error_id: &str) -> bool {
    [
        "io.systemd.Resolve.NoNameServers",
        "io.systemd.Resolve.QueryTimedOut",
        "io.systemd.Resolve.MaxAttemptsReached",
        "io.systemd.Resolve.NetworkDown",
    ]
    .contains(&error_id)
}

fn connect_to_resolved() -> sd_basic::Result<Varlink> {
    let mut link = Varlink::connect_address("/run/systemd/resolve/io.systemd.Resolve")?;
    link.set_relative_timeout(SD_RESOLVED_QUERY_TIMEOUT_USEC);
    Ok(link)
}

fn query_flag(name: &str, value: bool, flag: u64) -> u64 {
    match secure_getenv_bool(name) {
        Ok(b) if b == value => flag,
        Ok(_) | Err(Errno::ENXIO) => 0,
        Err(e) => {
            log_debug_errno_field!(e, "Failed to parse ${name}, ignoring.");
            0
        }
    }
}

/// Callers can turn off validation, synthetization, caching and so on.
fn query_flags() -> u64 {
    [
        ("SYSTEMD_NSS_RESOLVE_VALIDATE", SD_RESOLVED_NO_VALIDATE),
        ("SYSTEMD_NSS_RESOLVE_SYNTHESIZE", SD_RESOLVED_NO_SYNTHESIZE),
        ("SYSTEMD_NSS_RESOLVE_CACHE", SD_RESOLVED_NO_CACHE),
        ("SYSTEMD_NSS_RESOLVE_ZONE", SD_RESOLVED_NO_ZONE),
        (
            "SYSTEMD_NSS_RESOLVE_TRUST_ANCHOR",
            SD_RESOLVED_NO_TRUST_ANCHOR,
        ),
        ("SYSTEMD_NSS_RESOLVE_NETWORK", SD_RESOLVED_NO_NETWORK),
    ]
    .into_iter()
    .fold(0, |flags, (name, flag)| {
        flags | query_flag(name, false, flag)
    })
}

fn query_ifindex() -> u64 {
    let Some(e) = secure_getenv("SYSTEMD_NSS_RESOLVE_INTERFACE") else {
        return 0;
    };
    match rtnl_resolve_interface(&mut None, &e) {
        Ok(ifindex) => ifindex as u64,
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to resolve $SYSTEMD_NSS_RESOLVE_INTERFACE, ignoring"
            );
            0
        }
    }
}

/// Some applications cannot deal with an interface for an address that is not link local.
fn ifindex_to_scopeid(addr: &ResolvedAddress) -> u32 {
    match addr.address {
        IpAddr::V6(a) if a.is_unicast_link_local() => addr.ifindex as u32,
        _ => 0,
    }
}

/// The parameters of the reply. If resolved cannot be asked this is `Unavail`, so that another module is, and otherwise
/// it is something that nsswitch.conf can tell from that.
fn call(
    link: &mut Varlink,
    method: &str,
    parameters: Builder,
    no_data: bool,
) -> Result<Value, Failure> {
    let parameters = parameters
        .unsigned("flags", query_flags())
        .unsigned("ifindex", query_ifindex());
    let reply = link.call_full(method, parameters)?;
    // In both of the first cases upstream uses what sd_varlink_call() returned as an error number, which was 1.
    match reply.error_id.as_deref() {
        None | Some("") => Ok(reply.parameters),
        Some(id) if error_shall_try_again(id) => Err(Failure::TryAgain(-1)),
        Some(id) if error_shall_fallback(id) => Err(Failure::Unavail(-1)),
        Some("io.systemd.Resolve.NoSuchResourceRecord") if no_data => Err(Failure::NoData),
        Some(_) => Err(Failure::NotFound),
    }
}

fn resolve_hostname(name: &CStr, af: Option<c_int>) -> Result<ResolveHostnameReply, Failure> {
    let mut link = connect_to_resolved()?;
    let name = name.to_str().map_err(|_e| Errno::EUCLEAN)?;
    let mut parameters = Builder::new().string("name", name);
    if let Some(af) = af {
        parameters = parameters.integer("family", af);
    }
    let reply = call(
        &mut link,
        "io.systemd.Resolve.ResolveHostname",
        parameters,
        true,
    )?;
    let mut p = ResolveHostnameReply::default();
    dispatch_resolve_hostname_reply("", &reply, nss_json_dispatch_flags(), &mut p)?;
    Ok(p)
}

/// # Safety
/// To be called by glibc.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _nss_resolve_gethostbyname4_r(
    name: *const c_char,
    pat: *mut *mut GaihAddrtuple,
    buffer: *mut c_char,
    buflen: usize,
    errnop: *mut c_int,
    h_errnop: *mut c_int,
    ttlp: *mut i32,
) -> NssStatus {
    let resolve = || {
        // SAFETY: glibc passes a string.
        let name = unsafe { read_name(name) };
        let p = resolve_hostname(name, None)?;
        if p.addresses.is_empty() {
            return Err(Failure::NotFound);
        }
        let list: Vec<(IpAddr, u32)> = p
            .addresses
            .iter()
            .map(|a| (a.address, ifindex_to_scopeid(a)))
            .collect();
        // SAFETY: the buffer is there for this result only, and has this size.
        let first = unsafe { fill_addrtuples(&p.name, &list, false, buffer, buflen)? };
        // SAFETY: the list is not empty, and glibc passes a null pointer or a place for a tuple.
        unsafe { return_addrtuples(pat, first) };
        // SAFETY: null if glibc does not want it.
        unsafe { write_unless_null(ttlp, 0) };
        Ok(())
    };
    // SAFETY: both point to variables of glibc.
    unsafe { nss_entrypoint(errnop, h_errnop, resolve) }
}

/// # Safety
/// To be called by glibc.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _nss_resolve_gethostbyname3_r(
    name: *const c_char,
    af: c_int,
    result: *mut libc::hostent,
    buffer: *mut c_char,
    buflen: usize,
    errnop: *mut c_int,
    h_errnop: *mut c_int,
    ttlp: *mut i32,
    canonp: *mut *mut c_char,
) -> NssStatus {
    let resolve = || {
        let af = check_family(af).ok_or(Errno::EAFNOSUPPORT)?;
        // SAFETY: glibc passes a string.
        let name = unsafe { read_name(name) };
        let p = resolve_hostname(name, Some(af))?;
        let list: Vec<IpAddr> = p
            .addresses
            .iter()
            .map(|a| a.address)
            .filter(|a| family_of(a) == af)
            .collect();
        if list.is_empty() {
            return Err(Failure::NoData);
        }
        // SAFETY: the buffer is there for this result only, and has this size.
        let hostent = unsafe { fill_hostent(&p.name, &[], af, &list, buffer, buflen)? };
        // SAFETY: null if glibc does not want it.
        unsafe { write_unless_null(ttlp, 0) };
        // SAFETY: as above.
        unsafe { write_unless_null(canonp, hostent.h_name) };
        // SAFETY: glibc passes a place for it.
        unsafe { result.write(hostent) };
        Ok(())
    };
    // SAFETY: both point to variables of glibc.
    unsafe { nss_entrypoint(errnop, h_errnop, resolve) }
}

/// Unlike [`fill_hostent`] this puts the names last.
///
/// # Safety
/// As for [`Buffer::new`].
unsafe fn fill_names(
    names: &[&str],
    addr: IpAddr,
    buffer: *mut c_char,
    buflen: usize,
) -> Result<libc::hostent, Failure> {
    let addr_bytes = octets(&addr);
    let ms = names.iter().map(|n| align(n.len() + 1)).sum::<usize>()
        + align(addr_bytes.len())
        + (2 + names.len()) * size_of::<*mut c_char>();
    // SAFETY: as above.
    let mut buffer = unsafe { Buffer::new(buffer, buflen, ms)? };
    let r_addr = buffer.bytes(&addr_bytes);
    let h_addr_list = buffer.pointers(&[r_addr]);
    // All names but the first, and a null pointer.
    let h_aliases = buffer.array::<*mut c_char>(names.len());
    let names: Vec<_> = names.iter().map(|n| buffer.string(n)).collect();
    for (i, alias) in names[1..]
        .iter()
        .copied()
        .chain([std::ptr::null_mut()])
        .enumerate()
    {
        // SAFETY: these are as many as there are names.
        unsafe { h_aliases.wrapping_add(i).write(alias) };
    }
    Ok(libc::hostent {
        h_name: names[0],
        h_aliases,
        h_addrtype: family_of(&addr),
        h_length: addr_bytes.len() as c_int,
        h_addr_list,
    })
}

/// # Safety
/// To be called by glibc.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _nss_resolve_gethostbyaddr2_r(
    addr: *const libc::c_void,
    len: libc::socklen_t,
    af: c_int,
    result: *mut libc::hostent,
    buffer: *mut c_char,
    buflen: usize,
    errnop: *mut c_int,
    h_errnop: *mut c_int,
    ttlp: *mut i32,
) -> NssStatus {
    let resolve = || {
        // SAFETY: glibc passes an address of this length.
        let addr = unsafe { read_address(addr, len, af)? };
        let mut link = connect_to_resolved()?;
        let parameters = Builder::new()
            .byte_array("address", &octets(&addr))
            .integer("family", af);
        let reply = call(
            &mut link,
            "io.systemd.Resolve.ResolveAddress",
            parameters,
            false,
        )?;
        let mut p = ResolveAddressReply::default();
        dispatch_resolve_address_reply("", &reply, nss_json_dispatch_flags(), &mut p)?;
        if p.names.is_empty() {
            return Err(Failure::NotFound);
        }

        let names: Vec<&str> = p.names.iter().map(|n| n.name.as_str()).collect();
        // SAFETY: the buffer is there for this result only, and has this size.
        let hostent = unsafe { fill_names(&names, addr, buffer, buflen)? };
        // SAFETY: null if glibc does not want it.
        unsafe { write_unless_null(ttlp, 0) };
        // SAFETY: glibc passes a place for it.
        unsafe { result.write(hostent) };
        Ok(())
    };
    // SAFETY: both point to variables of glibc.
    unsafe { nss_entrypoint(errnop, h_errnop, resolve) }
}

nss_gethostbyname_fallbacks!(
    _nss_resolve_gethostbyname_r,
    _nss_resolve_gethostbyname2_r,
    _nss_resolve_gethostbyname3_r
);
nss_gethostbyaddr_fallbacks!(_nss_resolve_gethostbyaddr_r, _nss_resolve_gethostbyaddr2_r);
