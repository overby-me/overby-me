use crate::idl::*;

pub const TYPE_DNS_PROTOCOL: Symbol = enum_type(
    "DNSProtocol",
    &[
        comment("DNS"),
        enum_value("dns"),
        comment("Multicast DNS"),
        enum_value("mdns"),
        comment("LLMNR"),
        enum_value("llmnr"),
    ],
);

pub const TYPE_DNS_OVER_TLS_MODE: Symbol = enum_type(
    "DNSOverTLSMode",
    &[
        comment("DNSOverTLS is disabled."),
        enum_value("no"),
        comment("DNSOverTLS is enabled."),
        enum_value("yes"),
        comment("Try to use DNSOverTLS, but disabled when the server does not support it."),
        enum_value("opportunistic"),
    ],
);

pub const TYPE_RESOLVE_SUPPORT: Symbol = enum_type(
    "ResolveSupport",
    &[
        comment("The protocol is disabled."),
        enum_value("no"),
        comment("The protocol is enabled."),
        enum_value("yes"),
        comment("The protocol is used only for resolving."),
        enum_value("resolve"),
    ],
);

pub const TYPE_RESOLV_CONF_MODE: Symbol = enum_type(
    "ResolvConfMode",
    &[
        comment("/etc/resolv.conf is a symbolic link to /run/systemd/resolve/resolv.conf."),
        enum_value("uplink"),
        comment("/etc/resolv.conf is a symbolic link to /run/systemd/resolve/stub-resolv.conf."),
        enum_value("stub"),
        comment("/etc/resolv.conf is a symbolic link to /usr/lib/systemd/resolv.conf."),
        enum_value("static"),
        comment("/etc/resolv.conf does not exist."),
        enum_value("missing"),
        comment("/etc/resolv.conf is not managed by systemd-resolved."),
        enum_value("foreign"),
    ],
);

pub const TYPE_RESOURCE_KEY: Symbol = struct_type(
    "ResourceKey",
    &[
        comment("The RR class, almost always IN, i.e 0x01. If unspecified defaults to IN."),
        field("class", INT, NULLABLE),
        comment("The RR types, one of A, AAAA, PTR, …"),
        field("type", INT, 0),
        comment("The domain name."),
        field("name", STRING, 0),
    ],
);

pub const TYPE_RESOURCE_RECORD: Symbol = struct_type(
    "ResourceRecord",
    &[
        field_by_type("key", "ResourceKey", 0),
        field("priority", INT, NULLABLE),
        field("weight", INT, NULLABLE),
        field("port", INT, NULLABLE),
        field("name", STRING, NULLABLE),
        field("cpu", STRING, NULLABLE),
        field("os", STRING, NULLABLE),
        field("items", STRING, NULLABLE | ARRAY),
        field("address", INT, NULLABLE | ARRAY),
        field("mname", STRING, NULLABLE),
        field("rname", STRING, NULLABLE),
        field("serial", INT, NULLABLE),
        field("refresh", INT, NULLABLE),
        field("retry", INT, NULLABLE),
        field("expire", INT, NULLABLE),
        field("minimum", INT, NULLABLE),
        field("exchange", STRING, NULLABLE),
        field("version", INT, NULLABLE),
        field("size", INT, NULLABLE),
        field("horiz_pre", INT, NULLABLE),
        field("vert_pre", INT, NULLABLE),
        field("latitude", INT, NULLABLE),
        field("longitude", INT, NULLABLE),
        field("altitude", INT, NULLABLE),
        field("keyTag", INT, NULLABLE),
        field("algorithm", INT, NULLABLE),
        field("digestType", INT, NULLABLE),
        field("digest", STRING, NULLABLE),
        field("fptype", INT, NULLABLE),
        field("fingerprint", STRING, NULLABLE),
        field("flags", INT, NULLABLE),
        field("protocol", INT, NULLABLE),
        field("dnskey", STRING, NULLABLE),
        field("signer", STRING, NULLABLE),
        field("typeCovered", INT, NULLABLE),
        field("labels", INT, NULLABLE),
        field("originalTtl", INT, NULLABLE),
        field("expiration", INT, NULLABLE),
        field("inception", INT, NULLABLE),
        field("signature", STRING, NULLABLE),
        field("nextDomain", STRING, NULLABLE),
        field("types", INT, NULLABLE | ARRAY),
        field("iterations", INT, NULLABLE),
        field("salt", STRING, NULLABLE),
        field("hash", STRING, NULLABLE),
        field("certUsage", INT, NULLABLE),
        field("selector", INT, NULLABLE),
        field("matchingType", INT, NULLABLE),
        field("data", STRING, NULLABLE),
        field("tag", STRING, NULLABLE),
        field("value", STRING, NULLABLE),
        field("target", STRING, NULLABLE),
        field("svcparams", OBJECT, NULLABLE),
        field("order", INT, NULLABLE),
        field("preference", INT, NULLABLE),
        field("naptrFlags", STRING, NULLABLE),
        field("services", STRING, NULLABLE),
        field("regexp", STRING, NULLABLE),
        field("replacement", STRING, NULLABLE),
    ],
);

pub const TYPE_RESOLVED_ADDRESS: Symbol = struct_type(
    "ResolvedAddress",
    &[
        field("ifindex", INT, NULLABLE),
        field("family", INT, 0),
        field("address", INT, ARRAY),
    ],
);

pub const METHOD_RESOLVE_HOSTNAME: Symbol = method(
    "ResolveHostname",
    &[
        comment(
            "The Linux interface index for the network interface to search on. Typically left unspecified, in order to search on all interfaces.",
        ),
        input("ifindex", INT, NULLABLE),
        comment("The host name to resolve."),
        input("name", STRING, 0),
        comment("The address family to search for, one of AF_INET or AF_INET6."),
        input("family", INT, NULLABLE),
        comment("Various search flags."),
        input("flags", INT, NULLABLE),
        comment("Array of resolved IP addresses"),
        output_by_type("addresses", "ResolvedAddress", ARRAY),
        comment("Canonical name of the host."),
        output("name", STRING, 0),
        comment("Various flags indicating details on discovered data."),
        output("flags", INT, 0),
    ],
);

pub const TYPE_RESOLVED_NAME: Symbol = struct_type(
    "ResolvedName",
    &[field("ifindex", INT, NULLABLE), field("name", STRING, 0)],
);

pub const TYPE_BROWSE_SERVICE_UPDATE_FLAG: Symbol = enum_type(
    "BrowseServiceUpdateFlag",
    &[
        comment("Indicates that the service was added."),
        enum_value("added"),
        comment("Indicates that the service was removed."),
        enum_value("removed"),
    ],
);

pub const TYPE_SERVICE_DATA: Symbol = struct_type(
    "ServiceData",
    &[
        field_by_type("updateFlag", "BrowseServiceUpdateFlag", 0),
        comment("The address family of the service, one of AF_INET or AF_INET6."),
        field("family", INT, 0),
        comment("The name of the service, e.g., 'My Service'. May be null if not specified."),
        field("name", STRING, NULLABLE),
        comment("The type of service, e.g., '_http._tcp'."),
        field("type", STRING, 0),
        comment("The domain in which the service resides, e.g., 'local'."),
        field("domain", STRING, 0),
        comment(
            "The Linux interface index for the network interface associated with this service.",
        ),
        field("ifindex", INT, 0),
    ],
);

pub const METHOD_RESOLVE_ADDRESS: Symbol = method(
    "ResolveAddress",
    &[
        comment(
            "The Linux interface index for the network interface to search on. Typically left unspecified, in order to search on all interfaces.",
        ),
        input("ifindex", INT, NULLABLE),
        comment("The address family of the specified address, one of AF_INET or AF_INET6."),
        input("family", INT, 0),
        comment(
            "The IP address to look up, either 4 or 16 integers (depending if an AF_INET or AF_INET6 address shall be resolved).",
        ),
        input("address", INT, ARRAY),
        input("flags", INT, NULLABLE),
        output_by_type("names", "ResolvedName", ARRAY),
        output("flags", INT, 0),
    ],
);

pub const TYPE_RESOLVED_SERVICE: Symbol = struct_type(
    "ResolvedService",
    &[
        field("priority", INT, 0),
        field("weight", INT, 0),
        field("port", INT, 0),
        field("hostname", STRING, 0),
        field("canonicalName", STRING, NULLABLE),
        field_by_type("addresses", "ResolvedAddress", ARRAY | NULLABLE),
    ],
);

pub const TYPE_RESOLVED_CANONICAL: Symbol = struct_type(
    "ResolvedCanonical",
    &[
        comment(
            "The DNS-SD name of the service. For simple SRV services this field is absent or null.",
        ),
        field("name", STRING, NULLABLE),
        field("type", STRING, 0),
        field("domain", STRING, 0),
    ],
);

pub const METHOD_RESOLVE_SERVICE: Symbol = method(
    "ResolveService",
    &[
        input("name", STRING, NULLABLE),
        input("type", STRING, NULLABLE),
        input("domain", STRING, 0),
        input("ifindex", INT, NULLABLE),
        input("family", INT, NULLABLE),
        input("flags", INT, NULLABLE),
        output_by_type("services", "ResolvedService", ARRAY),
        output("txt", STRING, ARRAY | NULLABLE),
        output_by_type("canonical", "ResolvedCanonical", 0),
        output("flags", INT, 0),
    ],
);

pub const TYPE_RESOLVED_RECORD: Symbol = struct_type(
    "ResolvedRecord",
    &[
        field("ifindex", INT, NULLABLE),
        field_by_type("rr", "ResourceRecord", NULLABLE),
        field("raw", STRING, 0),
    ],
);

pub const TYPE_DNS_SERVER: Symbol = struct_type(
    "DNSServer",
    &[
        comment("IPv4 or IPv6 address of the server."),
        field("address", INT, ARRAY),
        comment("IPv4 or IPv6 address of the server, formatted as a human-readable string."),
        field("addressString", STRING, NULLABLE),
        comment("Address family of the server, one of AF_INET or AF_INET6."),
        field("family", INT, 0),
        comment("Port number of the server."),
        field("port", INT, 0),
        comment("Interface index for which this server is configured."),
        field("ifindex", INT, NULLABLE),
        comment("Server Name Indication (SNI) of the server."),
        field("name", STRING, NULLABLE),
        comment("Indicates if the DNS server is accessible or not."),
        field("accessible", BOOL, 0),
    ],
);

pub const TYPE_SEARCH_DOMAIN: Symbol = struct_type(
    "SearchDomain",
    &[
        comment("Domain name."),
        field("name", STRING, 0),
        comment("Indicates whether or not this is a routing-only domain."),
        field("routeOnly", BOOL, 0),
        comment("Interface index for which this search domain is configured."),
        field("ifindex", INT, NULLABLE),
    ],
);

pub const TYPE_DNS_SCOPE: Symbol = struct_type(
    "DNSScope",
    &[
        comment("Protocol associated with this scope."),
        field_by_type("protocol", "DNSProtocol", 0),
        comment("Address family associated with this scope."),
        field("family", INT, NULLABLE),
        comment("Interface index associated with this scope."),
        field("ifindex", INT, NULLABLE),
        comment("Interface name associated with this scope."),
        field("ifname", STRING, NULLABLE),
        comment("DNSSEC mode associated with this scope."),
        field("dnssec", STRING, NULLABLE),
        comment("DNSOverTLS mode associated with this scope."),
        field_by_type("dnsOverTLS", "DNSOverTLSMode", NULLABLE),
    ],
);

pub const TYPE_DNS_CONFIGURATION: Symbol = struct_type(
    "DNSConfiguration",
    &[
        comment(
            "Interface name, if any, associated with this configuration. Empty for global configuration.",
        ),
        field("ifname", STRING, NULLABLE),
        comment(
            "Interface index, if any, associated with this configuration. Empty for global configuration.",
        ),
        field("ifindex", INT, NULLABLE),
        comment(
            "Delegate name, if any, associated with this configuration. Empty for global or link configurations.",
        ),
        field("delegate", STRING, NULLABLE),
        comment(
            "Indicates whether or not this link's DNS servers will be used for resolving domain names that do not match any link's configured domains.",
        ),
        field("defaultRoute", BOOL, NULLABLE),
        comment("DNS server currently selected to use for lookups."),
        field_by_type("currentServer", "DNSServer", NULLABLE),
        comment("Array of configured DNS servers."),
        field_by_type("servers", "DNSServer", ARRAY | NULLABLE),
        comment("Array of configured fallback DNS servers, set for global configuration only."),
        field_by_type("fallbackServers", "DNSServer", ARRAY | NULLABLE),
        comment("Array of configured search domains."),
        field_by_type("searchDomains", "SearchDomain", ARRAY | NULLABLE),
        comment("Array of configured DNSSEC negative trust anchors."),
        field("negativeTrustAnchors", STRING, ARRAY | NULLABLE),
        comment("DNSSEC mode."),
        field("dnssec", STRING, NULLABLE),
        comment(
            "Indicates if the current DNS server supports DNSSEC. Always false if DNSSEC mode is \"no\".",
        ),
        field("dnssecSupported", BOOL, NULLABLE),
        comment("DNSOverTLS mode."),
        field_by_type("dnsOverTLS", "DNSOverTLSMode", NULLABLE),
        comment("LLMNR support."),
        field("llmnr", STRING, NULLABLE),
        comment("mDNS support."),
        field_by_type("mDNS", "ResolveSupport", NULLABLE),
        comment("resolv.conf mode, set for global configuration only."),
        field_by_type("resolvConfMode", "ResolvConfMode", NULLABLE),
        comment("Array of current DNS scopes."),
        field_by_type("scopes", "DNSScope", ARRAY | NULLABLE),
    ],
);

pub const METHOD_RESOLVE_RECORD: Symbol = method(
    "ResolveRecord",
    &[
        input("ifindex", INT, NULLABLE),
        input("name", STRING, 0),
        input("class", INT, NULLABLE),
        input("type", INT, 0),
        input("flags", INT, NULLABLE),
        output_by_type("rrs", "ResolvedRecord", ARRAY),
        output("flags", INT, 0),
    ],
);

pub const METHOD_BROWSE_SERVICES: Symbol = method_full(
    "BrowseServices",
    REQUIRES_MORE,
    &[
        comment(
            "The domain to browse for services. If null, the default browsing domain local is used.",
        ),
        input("domain", STRING, NULLABLE),
        comment("The service type to browse for (e.g., '_http._tcp')."),
        input("type", STRING, NULLABLE),
        comment("The Linux interface index for the network interface to search on."),
        input("ifindex", INT, NULLABLE),
        comment("Various browsing flags to modify the operation."),
        input("flags", INT, NULLABLE),
        comment("An array of service data containing information about discovered services."),
        output_by_type("browserServiceData", "ServiceData", ARRAY),
    ],
);

pub const METHOD_DUMP_DNS_CONFIGURATION: Symbol = method(
    "DumpDNSConfiguration",
    &[
        comment("The current global and per-interface DNS configurations"),
        output_by_type("configuration", "DNSConfiguration", ARRAY),
    ],
);

pub const ERROR_NO_NAME_SERVERS: Symbol = error("NoNameServers", &[]);

pub const ERROR_NO_SUCH_RESOURCE_RECORD: Symbol = error("NoSuchResourceRecord", &[]);

pub const ERROR_QUERY_TIMED_OUT: Symbol = error("QueryTimedOut", &[]);

pub const ERROR_MAX_ATTEMPTS_REACHED: Symbol = error("MaxAttemptsReached", &[]);

pub const ERROR_INVALID_REPLY: Symbol = error("InvalidReply", &[]);

pub const ERROR_QUERY_ABORTED: Symbol = error("QueryAborted", &[]);

pub const ERROR_QUERY_REFUSED: Symbol = error("QueryRefused", &[]);

pub const ERROR_DNSSEC_VALIDATION_FAILED: Symbol = error(
    "DNSSECValidationFailed",
    &[
        field("result", STRING, 0),
        field("extendedDNSErrorCode", INT, NULLABLE),
        field("extendedDNSErrorMessage", STRING, NULLABLE),
    ],
);

pub const ERROR_NO_TRUST_ANCHOR: Symbol = error("NoTrustAnchor", &[]);

pub const ERROR_RESOURCE_RECORD_TYPE_UNSUPPORTED: Symbol =
    error("ResourceRecordTypeUnsupported", &[]);

pub const ERROR_NETWORK_DOWN: Symbol = error("NetworkDown", &[]);

pub const ERROR_NO_SOURCE: Symbol = error("NoSource", &[]);

pub const ERROR_STUB_LOOP: Symbol = error("StubLoop", &[]);

pub const ERROR_DNS_ERROR: Symbol = error(
    "DNSError",
    &[
        field("rcode", INT, 0),
        field("queryString", STRING, 0),
        field("extendedDNSErrorCode", INT, NULLABLE),
        field("extendedDNSErrorMessage", STRING, NULLABLE),
    ],
);

pub const ERROR_CNAME_LOOP: Symbol = error("CNAMELoop", &[]);

pub const ERROR_BAD_ADDRESS_SIZE: Symbol = error("BadAddressSize", &[]);

pub const ERROR_RESOURCE_RECORD_TYPE_INVALID_FOR_QUERY: Symbol =
    error("ResourceRecordTypeInvalidForQuery", &[]);

pub const ERROR_ZONE_TRANSFERS_NOT_PERMITTED: Symbol = error("ZoneTransfersNotPermitted", &[]);

pub const ERROR_RESOURCE_RECORD_TYPE_OBSOLETE: Symbol = error("ResourceRecordTypeObsolete", &[]);

pub const ERROR_INCONSISTENT_SERVICE_RECORDS: Symbol = error("InconsistentServiceRecords", &[]);

pub const ERROR_SERVICE_NOT_PROVIDED: Symbol = error("ServiceNotProvided", &[]);

pub static VL_INTERFACE_IO_SYSTEMD_RESOLVE: Interface = interface(
    "io.systemd.Resolve",
    &[
        symbol_comment("Resolves a hostname to one or more IP addresses."),
        METHOD_RESOLVE_HOSTNAME,
        symbol_comment("Resolves an IP address to a hostname."),
        METHOD_RESOLVE_ADDRESS,
        symbol_comment("Resolves a named DNS-SD or unnamed simple SRV service."),
        METHOD_RESOLVE_SERVICE,
        symbol_comment("Resolves a domain name to one or more DNS resource records."),
        METHOD_RESOLVE_RECORD,
        symbol_comment("Starts browsing for DNS-SD services of specified type."),
        METHOD_BROWSE_SERVICES,
        symbol_comment("Current global and per-link DNS configurations."),
        METHOD_DUMP_DNS_CONFIGURATION,
        symbol_comment("The type of protocol."),
        TYPE_DNS_PROTOCOL,
        symbol_comment("The mode of DNSOverTLS."),
        TYPE_DNS_OVER_TLS_MODE,
        symbol_comment("Whether the protocol is enabled."),
        TYPE_RESOLVE_SUPPORT,
        symbol_comment("The management mode of /etc/resolve.conf file."),
        TYPE_RESOLV_CONF_MODE,
        symbol_comment("Encapsulates a resolved address."),
        TYPE_RESOLVED_ADDRESS,
        symbol_comment("Encapsulates a resolved host name."),
        TYPE_RESOLVED_NAME,
        symbol_comment("Encapsulates resolved service information."),
        TYPE_RESOLVED_SERVICE,
        symbol_comment(
            "Encapsulates the canonical name, type and domain of a DNS-SD or simple SRV service. Note that due to CNAME redirections and similar, a named DNS-SD service might resolve to a canonical service that is an unnamed simple SRV service. Or in other words: resolving a named service might return an unnamed canonical service.",
        ),
        TYPE_RESOLVED_CANONICAL,
        symbol_comment("The 'key' part of a DNS resource record."),
        TYPE_RESOURCE_KEY,
        symbol_comment("A full DNS resource record.."),
        TYPE_RESOURCE_RECORD,
        symbol_comment("Encapsulates information about a resolved DNS resource record "),
        TYPE_RESOLVED_RECORD,
        symbol_comment(
            "Describes the update flag for browsing services, indicating whether a service was added or removed during browsing.",
        ),
        TYPE_BROWSE_SERVICE_UPDATE_FLAG,
        symbol_comment("Encapsulates the service data obtained from browsing."),
        TYPE_SERVICE_DATA,
        symbol_comment("Encapsulates a DNS server address specification."),
        TYPE_DNS_SERVER,
        symbol_comment("Encapsulates a search domain specification."),
        TYPE_SEARCH_DOMAIN,
        symbol_comment(
            "Encapsulates a global or per-link DNS configuration, including configured DNS servers, search domains, and more.",
        ),
        TYPE_DNS_CONFIGURATION,
        symbol_comment("Encapsulates a DNS scope specification."),
        TYPE_DNS_SCOPE,
        ERROR_NO_NAME_SERVERS,
        ERROR_NO_SUCH_RESOURCE_RECORD,
        ERROR_QUERY_TIMED_OUT,
        ERROR_MAX_ATTEMPTS_REACHED,
        ERROR_INVALID_REPLY,
        ERROR_QUERY_ABORTED,
        ERROR_QUERY_REFUSED,
        ERROR_DNSSEC_VALIDATION_FAILED,
        ERROR_NO_TRUST_ANCHOR,
        ERROR_RESOURCE_RECORD_TYPE_UNSUPPORTED,
        ERROR_NETWORK_DOWN,
        ERROR_NO_SOURCE,
        ERROR_STUB_LOOP,
        ERROR_DNS_ERROR,
        ERROR_CNAME_LOOP,
        ERROR_BAD_ADDRESS_SIZE,
        ERROR_RESOURCE_RECORD_TYPE_INVALID_FOR_QUERY,
        ERROR_ZONE_TRANSFERS_NOT_PERMITTED,
        ERROR_RESOURCE_RECORD_TYPE_OBSOLETE,
        symbol_comment(
            "The DNS resource records of the specified service are not consistent (e.g. lacks a DNS-SD service type when resolved).",
        ),
        ERROR_INCONSISTENT_SERVICE_RECORDS,
        symbol_comment(
            "The service is explicitly not provided on the queried domain (RFC 2782 root domain SRV record).",
        ),
        ERROR_SERVICE_NOT_PROVIDED,
    ],
);
