use super::varlink_io_systemd_resolve::TYPE_RESOURCE_KEY;
use super::varlink_io_systemd_resolve::TYPE_RESOURCE_RECORD;
use crate::idl::*;

pub const TYPE_ANSWER: Symbol = struct_type(
    "Answer",
    &[
        comment(
            "A resource record that shall be looked up. Note that this field is (currently) mostly decoration, useful for debugging, and may be omitted. The data actually used is encoded in the 'raw' field.",
        ),
        field_by_type("rr", "ResourceRecord", NULLABLE),
        comment(
            "A resource record encoded in DNS wire format, in turn encoded in Base64. This is the actual data returned to the application, and should carry the same information as the 'rr' field, just in a different encoding.",
        ),
        field("raw", STRING, 0),
    ],
);

pub const TYPE_QUESTION: Symbol = struct_type(
    "Question",
    &[
        comment("A resource record key that shall be looked up."),
        field_by_type("key", "ResourceKey", 0),
    ],
);

pub const METHOD_QUERY_FILTER: Symbol = method_full(
    "QueryFilter",
    SUPPORTS_MORE,
    &[
        comment(
            "A list of domains this hook is interested in. Lookups for domains not listed here will not be passed to the Hook via ResolveRecord(). If this field is not set, requests for all domains will be passed to the hook. Note that this applies recursively, i.e. a domain of a lookup is considered matching the listed domains both if it exactly matches it, and in case only a suffix of it matches it. If this is set to an empty array the hook is disabled.",
        ),
        output("filterDomains", STRING, NULLABLE | ARRAY),
        comment(
            "Require the specified number of labels or more in a domain for the hook to be considered.",
        ),
        output("filterLabelsMin", INT, NULLABLE),
        comment(
            "Require the specified number of labels or less in a domain for the hook to be considered.",
        ),
        output("filterLabelsMax", INT, NULLABLE),
    ],
);

pub const METHOD_RESOLVE_RECORD: Symbol = method(
    "ResolveRecord",
    &[
        comment(
            "The question being looked up, i.e. a combination of resource record keys. Note that unlike DNS queries on the wire these lookups can carry multiple key requests, albeit closely related ones. Specifically, lookups for A+AAAA for the same hostname are submitted as one question, as are lookups for TXT+SRV when doing DNS-SD resolution. Moreover, when looking up resources with non-ASCII characters, they are placed together in a single question, once with labels encoded in UTF-8, and once in IDNA. Hook implementations must be able to deal with these and other similar combinations of resource key requests, and reply with all matching answers at once, or fail them as one. Partial success/failure combinations are not supported.",
        ),
        input_by_type("question", "Question", ARRAY),
        comment(
            "A DNS response code. If a hook sets this return parameter further processing of the lookup via regular protocols such as DNS, LLMNR, mDNS is skipped, and the return code returned immediately. In other words, if a hook intends to let the request pass to normal resolution, it should not set this return parameter.",
        ),
        output("rcode", INT, NULLABLE),
        comment(
            "An answer for a lookup, i.e. a combination of resource records, matching the request. This should only be set when the 'rcode' parameter is returned as 0 (SUCCESS).",
        ),
        output_by_type("answer", "Answer", ARRAY | NULLABLE),
    ],
);

pub static VL_INTERFACE_IO_SYSTEMD_RESOLVE_HOOK: Interface = interface(
    "io.systemd.Resolve.Hook",
    &[
        interface_comment("Generic interface for implementing a domain name resolution hook."),
        symbol_comment("Encapsulates a positive lookup answer"),
        TYPE_ANSWER,
        symbol_comment("Encapsulates a lookup question"),
        TYPE_QUESTION,
        symbol_comment("Encapsulates the class/type/name part of a DNS resource record."),
        TYPE_RESOURCE_KEY,
        symbol_comment("Encapsulates a DNS resource record."),
        TYPE_RESOURCE_RECORD,
        symbol_comment(
            "Returns filter parameters for this hook. A hook service can implement this to reduce lookup requests, by enabling itself only for certain domains or certain numbers of labels in the name. It's recommended to implement this to reduce the number of redundant calls to each hook. Note that this is advisory only, and implementing services must be able to gracefully handle lookup requests that do not match this filter. This call is usually made with the 'more' flag set, in which case the connection is left open after the first reply, and the implementing hook services can send updates to the filter at any time. Whenever a further reply is sent the filter configured therein fully replaces any previously communicated filter.",
        ),
        METHOD_QUERY_FILTER,
        symbol_comment(
            "Sent whenever a resolution request is made. This typically takes the filter parameters returned by QueryFilter() into account, but this is not guaranteed.",
        ),
        METHOD_RESOLVE_RECORD,
    ],
);
