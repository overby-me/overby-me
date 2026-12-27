//! `src/shared/dns-configuration.c`: what systemd-resolved says about the servers and domains of the system and of each
//! interface.

use std::net::IpAddr;

use sd_basic::af_list::af_to_ipv4_ipv6;
use sd_basic::{Errno, Result};
use sd_varlink::dispatch_table;
use sd_varlink::json::{
    self, DispatchField, DispatchFlags, MANDATORY, RELAX, Value, VariantType, json_log,
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DnsServer {
    pub address: Option<IpAddr>,
    pub port: u16,
    pub ifindex: i32,
    pub server_name: Option<String>,
    pub accessible: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchDomain {
    pub name: String,
    pub route_only: bool,
    pub ifindex: i32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DnsScope {
    pub ifname: Option<String>,
    pub ifindex: i32,
    pub protocol: Option<String>,
    pub family: i32,
    pub dnssec_mode_str: Option<String>,
    pub dns_over_tls_mode_str: Option<String>,
}

/// That of the system has no interface.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DnsConfiguration {
    pub ifname: Option<String>,
    pub ifindex: i32,
    pub default_route: bool,
    pub current_dns_server: Option<DnsServer>,
    pub dns_servers: Vec<DnsServer>,
    pub search_domains: Vec<SearchDomain>,
    pub fallback_dns_servers: Vec<DnsServer>,
    pub dns_scopes: Vec<DnsScope>,
    pub dnssec_mode_str: Option<String>,
    pub dns_over_tls_mode_str: Option<String>,
    pub llmnr_mode_str: Option<String>,
    pub mdns_mode_str: Option<String>,
    pub negative_trust_anchors: Vec<String>,
    pub resolv_conf_mode_str: Option<String>,
    pub delegate: Option<String>,
    pub dnssec_supported: bool,
}

fn dispatch_dns_server(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    target: &mut Option<DnsServer>,
) -> Result {
    #[derive(Default)]
    struct Param {
        addr: Vec<u8>,
        family: i32,
        server: DnsServer,
    }
    const TABLE: &[DispatchField<Param>] = dispatch_table! { Param;
        "address",       VariantType::Array,    json::dispatch_byte_array,     addr,               MANDATORY;
        "addressString", _;
        "family",        VariantType::Integer,  json::dispatch_address_family, family,             MANDATORY;
        "port",          VariantType::Unsigned, json::dispatch_uint16,         server.port,        0;
        "ifindex",       VariantType::Unsigned, json::dispatch_ifindex,        server.ifindex,     RELAX;
        "name",          VariantType::String,   json::dispatch_string,         server.server_name, 0;
        "accessible",    VariantType::Boolean,  json::dispatch_bool,           server.accessible,  MANDATORY;
    };
    let mut p = Param::default();
    json::dispatch(v, TABLE, flags, &mut p)?;

    let address = match p.family {
        libc::AF_INET => <[u8; 4]>::try_from(p.addr.as_slice()).map(IpAddr::from),
        _ => <[u8; 16]>::try_from(p.addr.as_slice()).map(IpAddr::from),
    };
    p.server.address = Some(address.ok().ok_or_else(|| {
        json_log(
            flags,
            format_args!(
                "Dispatched address size ({}) is incompatible with the family ({}).",
                p.addr.len(),
                af_to_ipv4_ipv6(p.family).unwrap_or("(null)")
            ),
        );
        Errno::EINVAL
    })?);
    *target = Some(p.server);
    Ok(())
}

fn dispatch_search_domain(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    target: &mut Option<SearchDomain>,
) -> Result {
    fn dispatch_name(name: &str, v: &Value, flags: DispatchFlags, target: &mut String) -> Result {
        let mut s = None;
        json::dispatch_string(name, v, flags, &mut s)?;
        *target = s.unwrap_or_default();
        Ok(())
    }
    const TABLE: &[DispatchField<SearchDomain>] = dispatch_table! { SearchDomain;
        "name",      VariantType::String,   dispatch_name,          name,       MANDATORY;
        "routeOnly", VariantType::Boolean,  json::dispatch_bool,    route_only, MANDATORY;
        "ifindex",   VariantType::Unsigned, json::dispatch_ifindex, ifindex,    RELAX;
    };
    json::dispatch(v, TABLE, flags, target.insert(SearchDomain::default()))?;
    Ok(())
}

fn dispatch_dns_scope(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    target: &mut Option<DnsScope>,
) -> Result {
    const TABLE: &[DispatchField<DnsScope>] = dispatch_table! { DnsScope;
        "protocol",   VariantType::String,   json::dispatch_string,         protocol,              MANDATORY;
        "family",     VariantType::Integer,  json::dispatch_address_family, family,                RELAX;
        "ifname",     VariantType::String,   json::dispatch_string,         ifname,                0;
        "ifindex",    VariantType::Unsigned, json::dispatch_ifindex,        ifindex,               RELAX;
        "dnssec",     VariantType::String,   json::dispatch_string,         dnssec_mode_str,       0;
        "dnsOverTLS", VariantType::String,   json::dispatch_string,         dns_over_tls_mode_str, 0;
    };
    json::dispatch(v, TABLE, flags, target.insert(DnsScope::default()))?;
    Ok(())
}

/// The elements one by one with `dispatch_one`. `what` is what they should be, for the message.
fn dispatch_array<T>(
    (name, v, flags): (&str, &Value, DispatchFlags),
    dispatch_one: json::DispatchFn<Option<T>>,
    what: &str,
    target: &mut Vec<T>,
) -> Result {
    let mut l = Vec::new();
    for v in v.as_array().into_iter().flatten() {
        let mut one = None;
        dispatch_one(name, v, flags, &mut one).inspect_err(|_| {
            json_log(
                flags,
                format_args!("JSON array element is not a valid {what}."),
            )
        })?;
        l.extend(one);
    }
    *target = l;
    Ok(())
}

fn dispatch_dns_server_array(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    target: &mut Vec<DnsServer>,
) -> Result {
    dispatch_array((name, v, flags), dispatch_dns_server, "DNSServer", target)
}

fn dispatch_search_domain_array(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    target: &mut Vec<SearchDomain>,
) -> Result {
    dispatch_array(
        (name, v, flags),
        dispatch_search_domain,
        "SearchDomain",
        target,
    )
}

fn dispatch_dns_scope_array(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    target: &mut Vec<DnsScope>,
) -> Result {
    dispatch_array((name, v, flags), dispatch_dns_scope, "DNSScope", target)
}

impl DnsConfiguration {
    /// `dns_configuration_from_json()`
    pub fn from_json(v: &Value) -> Result<Self> {
        use VariantType::{Array, Boolean, Object, String, Unsigned};
        const TABLE: &[DispatchField<DnsConfiguration>] = dispatch_table! { DnsConfiguration;
            "ifname",               String,   json::dispatch_string,        ifname,                 0;
            "ifindex",              Unsigned, json::dispatch_ifindex,       ifindex,                RELAX;
            "defaultRoute",         Boolean,  json::dispatch_bool,          default_route,          0;
            "currentServer",        Object,   dispatch_dns_server,          current_dns_server,     0;
            "servers",              Array,    dispatch_dns_server_array,    dns_servers,            0;
            "searchDomains",        Array,    dispatch_search_domain_array, search_domains,         0;
            "dnssecSupported",      Boolean,  json::dispatch_bool,          dnssec_supported,       0;
            "dnssec",               String,   json::dispatch_string,        dnssec_mode_str,        0;
            "dnsOverTLS",           String,   json::dispatch_string,        dns_over_tls_mode_str,  0;
            "llmnr",                String,   json::dispatch_string,        llmnr_mode_str,         0;
            "mDNS",                 String,   json::dispatch_string,        mdns_mode_str,          0;
            "fallbackServers",      Array,    dispatch_dns_server_array,    fallback_dns_servers,   0;
            "negativeTrustAnchors", Array,    json::dispatch_strv,          negative_trust_anchors, 0;
            "resolvConfMode",       String,   json::dispatch_string,        resolv_conf_mode_str,   0;
            "scopes",               Array,    dispatch_dns_scope_array,     dns_scopes,             0;
            "delegate",             String,   json::dispatch_string,        delegate,               0;
        };
        let mut c = Self::default();
        json::dispatch(
            v,
            TABLE,
            DispatchFlags::LOG | DispatchFlags::ALLOW_EXTENSIONS,
            &mut c,
        )?;
        c.negative_trust_anchors.sort();
        Ok(c)
    }

    /// `dns_is_accessible()`: whether there is a server that can be reached.
    pub fn is_accessible(&self) -> bool {
        self.current_dns_server
            .iter()
            .chain(&self.dns_servers)
            .any(|s| s.accessible)
    }

    /// `dns_configuration_contains_search_domain()`
    pub fn contains_search_domain(&self, domain: &str) -> bool {
        self.search_domains.iter().any(|d| d.name == domain)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sd_varlink::json::ParseFlags;
    use std::net::{Ipv4Addr, Ipv6Addr};

    fn parse(text: &str) -> Result<DnsConfiguration> {
        DnsConfiguration::from_json(&json::parse(text, ParseFlags::empty()).unwrap())
    }

    #[test]
    fn link() {
        let c = parse(
            r#"{"ifname":"eth0","ifindex":3,"defaultRoute":true,
                "currentServer":{"address":[10,0,0,1],"addressString":"10.0.0.1","family":2,"port":53,"accessible":false},
                "servers":[{"address":[10,0,0,1],"family":2,"accessible":false},
                           {"address":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,1],"family":10,"name":"dns","accessible":true}],
                "searchDomains":[{"name":".","routeOnly":true,"ifindex":3}],
                "negativeTrustAnchors":["b","a"],
                "scopes":[{"protocol":"dns","ifname":"eth0","ifindex":3,"dnssec":"no"}],
                "somethingNew":1}"#,
        )
        .unwrap();
        assert_eq!(
            (c.ifname.as_deref(), c.ifindex, c.default_route),
            (Some("eth0"), 3, true)
        );
        let current = c.current_dns_server.as_ref().unwrap();
        assert_eq!(
            (current.address, current.port),
            (Some(Ipv4Addr::new(10, 0, 0, 1).into()), 53)
        );
        assert_eq!(c.dns_servers[1].address, Some(Ipv6Addr::LOCALHOST.into()));
        assert_eq!(c.negative_trust_anchors, ["a", "b"]);
        assert_eq!(c.dns_scopes[0].protocol.as_deref(), Some("dns"));
        assert!(c.is_accessible());
        assert!(c.contains_search_domain(".") && !c.contains_search_domain("example.com"));
    }

    #[test]
    fn invalid() {
        assert!(!parse("{}").unwrap().is_accessible());
        let server = |s: &str| parse(&format!(r#"{{"servers":[{s}]}}"#));
        assert_eq!(
            server(r#"{"address":[1,2,3],"family":2,"accessible":true}"#),
            Err(Errno::EINVAL)
        );
        assert_eq!(
            server(r#"{"address":[1,2,3,4],"family":10,"accessible":true}"#),
            Err(Errno::EINVAL)
        );
        assert_eq!(
            server(r#"{"address":[1,2,3,4],"family":2}"#),
            Err(Errno::ENXIO)
        );
        assert_eq!(
            parse(r#"{"searchDomains":[{"name":"a"}]}"#),
            Err(Errno::ENXIO)
        );
    }
}
