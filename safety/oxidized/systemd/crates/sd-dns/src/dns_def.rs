//! `src/basic/dns-def.h`

/// Length of a label with all escapes removed, without a dot at its end.
pub use sd_shared::dns_domain::DNS_LABEL_MAX;

/// Length of a full name of unescaped labels, without a dot at its end.
pub use sd_shared::dns_domain::DNS_HOSTNAME_MAX;

/// Length of a full name on the wire, with the empty label at its end.
pub use libsystemd_network::dns_domain::DNS_WIRE_FORMAT_HOSTNAME_MAX;

/// In the worst case, with everything escaped. C has room for a NUL byte in it.
pub const DNS_LABEL_ESCAPED_MAX: usize = DNS_LABEL_MAX * 4 + 1;

pub const DNS_N_LABELS_MAX: usize = 127;

/// RFC 1035, section 4.1.4: the two high bits say that a 16 bit field is a pointer, the others are the offset it points
/// to, which is thus the last position where a name can begin that is to be pointed to.
pub const DNS_COMPRESSION_POINTER_FLAG: u16 = 0xC000;
pub const DNS_COMPRESSION_OFFSET_MAX: u16 = 0x3FFF;
