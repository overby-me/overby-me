//! nss-myhostname: the module of glibc's name service switch that resolves the host name of this system, "localhost",
//! "_gateway" and "_outbound" without any configuration.

use std::ffi::{CStr, c_char, c_int};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use sd_basic::hostname_setup::{GetHostnameFlags, gethostname_full};
use sd_basic::hostname_util::{is_gateway_hostname, is_localhost, is_outbound_hostname};
use sd_basic::socket_address::socket_ipv6_is_enabled;
use sd_dns::local_addresses::{LocalAddress, local_addresses, local_gateways, local_outbounds};
use sd_dns::nss_util::{
    Failure, GaihAddrtuple, NssStatus, check_family, family_of, fill_addrtuples, fill_hostent,
    nss_entrypoint, read_address, read_name, return_addrtuples, write_unless_null,
};
use sd_dns::{nss_gethostbyaddr_fallbacks, nss_gethostbyname_fallbacks};

/// Unlike 127.0.0.1 this can be translated back to the host name. There is nothing like it for IPv6: ::1 becomes
/// "localhost" or so.
const LOCALADDRESS_IPV4: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);
const LOCALADDRESS_IPV6: Ipv6Addr = Ipv6Addr::LOCALHOST;

/// What is known about a name.
struct Found {
    canonical: String,
    addresses: Vec<LocalAddress>,
    /// What stands for IPv4 if there are no addresses.
    local_address_ipv4: Ipv4Addr,
    is_hostname: bool,
}

/// `gethostname_malloc()`
fn hostname() -> Result<String, Failure> {
    gethostname_full(GetHostnameFlags::ALLOW_LOCALHOST | GetHostnameFlags::FALLBACK_DEFAULT)
        .map_err(|_e| Failure::Hostname)
}

/// The addresses of the kind `af`, or all for `AF_UNSPEC`.
fn lookup(name: &CStr, af: c_int) -> Result<Found, Failure> {
    // Invalid characters are replaced by others that are not valid in a host name either.
    let name = name.to_string_lossy();
    let synthetic = |canonical: &str, addresses, local_address_ipv4| {
        Ok(Found {
            canonical: canonical.to_owned(),
            addresses,
            local_address_ipv4,
            is_hostname: false,
        })
    };

    // /etc/hosts is optional.
    if is_localhost(&name) {
        return synthetic("localhost", Vec::new(), Ipv4Addr::LOCALHOST);
    }
    let route = if is_gateway_hostname(&name) {
        Some(("_gateway", local_gateways(None, 0, af)))
    } else if is_outbound_hostname(&name) {
        Some(("_outbound", local_outbounds(None, 0, af)))
    } else {
        None
    };
    if let Some((canonical, addresses)) = route {
        return match addresses {
            Ok(addresses) if !addresses.is_empty() => {
                synthetic(canonical, addresses, Ipv4Addr::UNSPECIFIED)
            }
            _ => Err(Failure::NotFound),
        };
    }

    let hn = hostname()?;
    // With a single dot at the end as well.
    if !matches!(name.strip_prefix(&*hn), Some("" | ".")) {
        return Err(Failure::NotFound);
    }
    Ok(Found {
        canonical: hn,
        addresses: local_addresses(None, 0, af).unwrap_or_default(),
        local_address_ipv4: LOCALADDRESS_IPV4,
        is_hostname: true,
    })
}

/// Those of the family `af`, or if there are none what stands for them.
fn addresses_or_local(
    af: c_int,
    addresses: &[LocalAddress],
    local_address_ipv4: Ipv4Addr,
    ipv6_enabled: bool,
) -> Vec<IpAddr> {
    let list: Vec<IpAddr> = addresses
        .iter()
        .map(|a| a.address)
        .filter(|a| family_of(a) == af)
        .collect();
    if !list.is_empty() {
        list
    } else if af == libc::AF_INET {
        vec![local_address_ipv4.into()]
    } else if ipv6_enabled {
        vec![LOCALADDRESS_IPV6.into()]
    } else {
        Vec::new()
    }
}

/// Some applications cannot deal with an interface for an address that is not link local.
fn scopeid(a: &LocalAddress) -> u32 {
    match a.address {
        IpAddr::V6(v6) if v6.is_unicast_link_local() => a.ifindex as u32,
        _ => 0,
    }
}

/// # Safety
/// To be called by glibc.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _nss_myhostname_gethostbyname4_r(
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
        let found = lookup(name, libc::AF_UNSPEC)?;
        let list: Vec<(IpAddr, u32)> = if found.addresses.is_empty() {
            let ipv6 = socket_ipv6_is_enabled().then_some(LOCALADDRESS_IPV6.into());
            std::iter::once(found.local_address_ipv4.into())
                .chain(ipv6)
                .map(|a| (a, 0))
                .collect()
        } else {
            found
                .addresses
                .iter()
                .map(|a| (a.address, scopeid(a)))
                .collect()
        };
        // SAFETY: the buffer is there for this result only, and has this size.
        let first = unsafe { fill_addrtuples(&found.canonical, &list, true, buffer, buflen)? };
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
pub unsafe extern "C" fn _nss_myhostname_gethostbyname3_r(
    name: *const c_char,
    af: c_int,
    host: *mut libc::hostent,
    buffer: *mut c_char,
    buflen: usize,
    errnop: *mut c_int,
    h_errnop: *mut c_int,
    ttlp: *mut i32,
    canonp: *mut *mut c_char,
) -> NssStatus {
    let resolve = || {
        let af = check_family(af).ok_or(Failure::AddressFamily)?;
        let ipv6_enabled = af == libc::AF_INET6 && socket_ipv6_is_enabled();
        if af == libc::AF_INET6 && !ipv6_enabled {
            return Err(Failure::NotFound);
        }

        // SAFETY: glibc passes a string.
        let name = unsafe { read_name(name) };
        let found = lookup(name, af)?;
        let additional: &[&str] =
            if found.is_hostname && found.addresses.is_empty() && af == libc::AF_INET6 {
                &["localhost"]
            } else {
                &[]
            };
        let list = addresses_or_local(af, &found.addresses, found.local_address_ipv4, ipv6_enabled);
        // SAFETY: the buffer is there for this result only, and has this size.
        let hostent =
            unsafe { fill_hostent(&found.canonical, additional, af, &list, buffer, buflen)? };
        // SAFETY: null if glibc does not want it.
        unsafe { write_unless_null(ttlp, 0) };
        // SAFETY: as above.
        unsafe { write_unless_null(canonp, hostent.h_name) };
        // SAFETY: glibc passes a place for it.
        unsafe { host.write(hostent) };
        Ok(())
    };
    // SAFETY: both point to variables of glibc.
    unsafe { nss_entrypoint(errnop, h_errnop, resolve) }
}

/// # Safety
/// To be called by glibc.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _nss_myhostname_gethostbyaddr2_r(
    addr: *const libc::c_void,
    len: libc::socklen_t,
    af: c_int,
    host: *mut libc::hostent,
    buffer: *mut c_char,
    buflen: usize,
    errnop: *mut c_int,
    h_errnop: *mut c_int,
    ttlp: *mut i32,
) -> NssStatus {
    let resolve = || {
        // SAFETY: glibc passes an address of this length.
        let addr = unsafe { read_address(addr, len, af)? };
        let ipv6_enabled = af == libc::AF_INET6 && socket_ipv6_is_enabled();
        if af == libc::AF_INET6 && !ipv6_enabled {
            return Err(Failure::NotFound);
        }

        let is_addr = |a: &LocalAddress| a.address == addr;
        let mut canonical = None;
        let mut additional = None;
        let mut addresses = Vec::new();
        let mut local_address_ipv4 = LOCALADDRESS_IPV4;
        if addr == LOCALADDRESS_IPV4 {
            // The host name.
        } else if addr == Ipv4Addr::LOCALHOST {
            canonical = Some("localhost");
            local_address_ipv4 = Ipv4Addr::LOCALHOST;
        } else if addr == LOCALADDRESS_IPV6 {
            canonical = Some("localhost");
            additional = Some(hostname()?);
        } else {
            addresses = local_addresses(None, 0, af).unwrap_or_default();
            if !addresses.iter().any(is_addr) {
                addresses = local_gateways(None, 0, af).unwrap_or_default();
                if !addresses.iter().any(is_addr) {
                    return Err(Failure::NotFound);
                }
                canonical = Some("_gateway");
            }
        }

        let list = addresses_or_local(af, &addresses, local_address_ipv4, ipv6_enabled);
        let canonical = canonical.map_or_else(hostname, |s| Ok(s.to_owned()))?;
        let additional: Vec<&str> = additional.iter().map(String::as_str).collect();
        // SAFETY: the buffer is there for this result only, and has this size.
        let hostent = unsafe { fill_hostent(&canonical, &additional, af, &list, buffer, buflen)? };
        // SAFETY: null if glibc does not want it.
        unsafe { write_unless_null(ttlp, 0) };
        // SAFETY: glibc passes a place for it.
        unsafe { host.write(hostent) };
        Ok(())
    };
    // SAFETY: both point to variables of glibc.
    unsafe { nss_entrypoint(errnop, h_errnop, resolve) }
}

nss_gethostbyname_fallbacks!(
    _nss_myhostname_gethostbyname_r,
    _nss_myhostname_gethostbyname2_r,
    _nss_myhostname_gethostbyname3_r
);
nss_gethostbyaddr_fallbacks!(
    _nss_myhostname_gethostbyaddr_r,
    _nss_myhostname_gethostbyaddr2_r
);
