use super::varlink_io_systemd_resolve::TYPE_DNS_CONFIGURATION;
use super::varlink_io_systemd_resolve::TYPE_DNS_OVER_TLS_MODE;
use super::varlink_io_systemd_resolve::TYPE_DNS_PROTOCOL;
use super::varlink_io_systemd_resolve::TYPE_DNS_SCOPE;
use super::varlink_io_systemd_resolve::TYPE_DNS_SERVER;
use super::varlink_io_systemd_resolve::TYPE_RESOLV_CONF_MODE;
use super::varlink_io_systemd_resolve::TYPE_RESOLVE_SUPPORT;
use super::varlink_io_systemd_resolve::TYPE_RESOURCE_KEY;
use super::varlink_io_systemd_resolve::TYPE_RESOURCE_RECORD;
use super::varlink_io_systemd_resolve::TYPE_SEARCH_DOMAIN;
use super::{POLKIT_INPUT, POLKIT_INPUT_COMMENT};
use crate::idl::*;

pub const TYPE_RESOURCE_RECORD_ARRAY: Symbol = struct_type(
    "ResourceRecordArray",
    &[
        field_by_type("rr", "ResourceRecord", NULLABLE),
        field("raw", STRING, 0),
    ],
);

pub const TYPE_ANSWER: Symbol = struct_type(
    "Answer",
    &[
        field_by_type("rr", "ResourceRecord", NULLABLE),
        field("raw", STRING, 0),
        field("ifindex", INT, NULLABLE),
    ],
);

pub const METHOD_SUBSCRIBE_QUERY_RESULTS: Symbol = method_full(
    "SubscribeQueryResults",
    REQUIRES_MORE,
    &[
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        output("ready", BOOL, NULLABLE),
        output("state", STRING, NULLABLE),
        output("result", STRING, NULLABLE),
        output("rcode", INT, NULLABLE),
        output("errno", INT, NULLABLE),
        output("extendedDNSErrorCode", INT, NULLABLE),
        output("extendedDNSErrorMessage", STRING, NULLABLE),
        output_by_type("question", "ResourceKey", NULLABLE | ARRAY),
        output_by_type("collectedQuestions", "ResourceKey", NULLABLE | ARRAY),
        output_by_type("answer", "Answer", NULLABLE | ARRAY),
    ],
);

pub const TYPE_CACHE_ENTRY: Symbol = struct_type(
    "CacheEntry",
    &[
        field_by_type("key", "ResourceKey", 0),
        field_by_type("rrs", "ResourceRecordArray", NULLABLE | ARRAY),
        field("type", STRING, NULLABLE),
        field("until", INT, 0),
    ],
);

pub const TYPE_SCOPE_CACHE: Symbol = struct_type(
    "ScopeCache",
    &[
        field_by_type("protocol", "DNSProtocol", 0),
        field("family", INT, NULLABLE),
        field("ifindex", INT, NULLABLE),
        field("ifname", STRING, NULLABLE),
        field_by_type("cache", "CacheEntry", ARRAY),
        field("dnssec", STRING, NULLABLE),
        field_by_type("dnsOverTLS", "DNSOverTLSMode", NULLABLE),
    ],
);

pub const METHOD_DUMP_CACHE: Symbol = method(
    "DumpCache",
    &[
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        output_by_type("dump", "ScopeCache", ARRAY),
    ],
);

pub const TYPE_SERVER_STATE: Symbol = struct_type(
    "ServerState",
    &[
        field("Server", STRING, 0),
        field("Type", STRING, 0),
        field("Interface", STRING, NULLABLE),
        field("InterfaceIndex", INT, NULLABLE),
        field("VerifiedFeatureLevel", STRING, 0),
        field("PossibleFeatureLevel", STRING, 0),
        field("DNSSECMode", STRING, 0),
        field("DNSSECSupported", BOOL, 0),
        field("ReceivedUDPFragmentMax", INT, 0),
        field("FailedUDPAttempts", INT, 0),
        field("FailedTCPAttempts", INT, 0),
        field("PacketTruncated", BOOL, 0),
        field("PacketBadOpt", BOOL, 0),
        field("PacketRRSIGMissing", BOOL, 0),
        field("PacketInvalid", BOOL, 0),
        field("PacketDoOff", BOOL, 0),
    ],
);

pub const METHOD_DUMP_SERVER_STATE: Symbol = method(
    "DumpServerState",
    &[
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        output_by_type("dump", "ServerState", ARRAY),
    ],
);

pub const TYPE_TRANSACTION_STATISTICS: Symbol = struct_type(
    "TransactionStatistics",
    &[
        field("currentTransactions", INT, 0),
        field("totalTransactions", INT, 0),
        field("totalTimeouts", INT, 0),
        field("totalTimeoutsServedStale", INT, 0),
        field("totalFailedResponses", INT, 0),
        field("totalFailedResponsesServedStale", INT, 0),
    ],
);

pub const TYPE_CACHE_STATISTICS: Symbol = struct_type(
    "CacheStatistics",
    &[
        field("size", INT, 0),
        field("hits", INT, 0),
        field("misses", INT, 0),
    ],
);

pub const TYPE_DNSSEC_STATISTICS: Symbol = struct_type(
    "DnssecStatistics",
    &[
        field("secure", INT, 0),
        field("insecure", INT, 0),
        field("bogus", INT, 0),
        field("indeterminate", INT, 0),
    ],
);

pub const METHOD_DUMP_STATISTICS: Symbol = method(
    "DumpStatistics",
    &[
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        output_by_type("transactions", "TransactionStatistics", 0),
        output_by_type("cache", "CacheStatistics", 0),
        output_by_type("dnssec", "DnssecStatistics", 0),
    ],
);

pub const METHOD_RESET_STATISTICS: Symbol =
    method("ResetStatistics", &[POLKIT_INPUT_COMMENT, POLKIT_INPUT]);

pub const METHOD_SUBSCRIBE_DNS_CONFIGURATION: Symbol = method_full(
    "SubscribeDNSConfiguration",
    REQUIRES_MORE,
    &[
        POLKIT_INPUT,
        comment("The current global and per-interface DNS configurations"),
        output_by_type("configuration", "DNSConfiguration", ARRAY),
    ],
);

pub const METHOD_FLUSH_CACHES: Symbol =
    method("FlushCaches", &[POLKIT_INPUT_COMMENT, POLKIT_INPUT]);

pub const METHOD_RESET_SERVER_FEATURES: Symbol =
    method("ResetServerFeatures", &[POLKIT_INPUT_COMMENT, POLKIT_INPUT]);

pub static VL_INTERFACE_IO_SYSTEMD_RESOLVE_MONITOR: Interface = interface(
    "io.systemd.Resolve.Monitor",
    &[
        METHOD_SUBSCRIBE_QUERY_RESULTS,
        METHOD_DUMP_CACHE,
        METHOD_DUMP_SERVER_STATE,
        METHOD_DUMP_STATISTICS,
        METHOD_RESET_STATISTICS,
        TYPE_DNS_PROTOCOL,
        TYPE_DNS_OVER_TLS_MODE,
        TYPE_RESOLVE_SUPPORT,
        TYPE_RESOLV_CONF_MODE,
        TYPE_RESOURCE_KEY,
        TYPE_RESOURCE_RECORD,
        TYPE_RESOURCE_RECORD_ARRAY,
        TYPE_ANSWER,
        TYPE_CACHE_ENTRY,
        TYPE_SCOPE_CACHE,
        TYPE_TRANSACTION_STATISTICS,
        TYPE_CACHE_STATISTICS,
        TYPE_DNSSEC_STATISTICS,
        TYPE_SERVER_STATE,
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
        symbol_comment(
            "Sends the complete global and per-link DNS configurations when any changes are made to them. The current configurations are given immediately when this method is invoked.",
        ),
        METHOD_SUBSCRIBE_DNS_CONFIGURATION,
        symbol_comment("Flushes all DNS resource record caches the service maintains locally."),
        METHOD_FLUSH_CACHES,
        symbol_comment(
            "Flushes all feature level information the resolver learnt about specific servers, and ensures that the server feature probing logic is started from the beginning with the next look-up request.",
        ),
        METHOD_RESET_SERVER_FEATURES,
    ],
);
