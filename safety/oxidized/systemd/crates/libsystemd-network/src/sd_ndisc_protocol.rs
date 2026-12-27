//! `src/systemd/sd-ndisc-protocol.h`, and what `netinet/icmp6.h` has about these messages.

// RFC 4861, section 4.6, and https://www.iana.org/assignments/icmpv6-parameters/icmpv6-parameters.xhtml#icmpv6-parameters-5
pub const SD_NDISC_OPTION_SOURCE_LL_ADDRESS: u8 = 1;
pub const SD_NDISC_OPTION_TARGET_LL_ADDRESS: u8 = 2;
pub const SD_NDISC_OPTION_PREFIX_INFORMATION: u8 = 3;
pub const SD_NDISC_OPTION_REDIRECTED_HEADER: u8 = 4;
pub const SD_NDISC_OPTION_MTU: u8 = 5;
pub const SD_NDISC_OPTION_NBMA_SHORTCUT_LIMIT: u8 = 6;
pub const SD_NDISC_OPTION_ADVERTISEMENT_INTERVAL: u8 = 7;
pub const SD_NDISC_OPTION_HOME_AGENT: u8 = 8;
pub const SD_NDISC_OPTION_SOURCE_ADDRESS_LIST: u8 = 9;
pub const SD_NDISC_OPTION_TARGET_ADDRESS_LIST: u8 = 10;
pub const SD_NDISC_OPTION_CGA: u8 = 11;
pub const SD_NDISC_OPTION_RSA_SIGNATURE: u8 = 12;
pub const SD_NDISC_OPTION_TIMESTAMP: u8 = 13;
pub const SD_NDISC_OPTION_NONCE: u8 = 14;
pub const SD_NDISC_OPTION_TRUST_ANCHOR: u8 = 15;
pub const SD_NDISC_OPTION_CERTIFICATE: u8 = 16;
pub const SD_NDISC_OPTION_IP_ADDRESS_PREFIX: u8 = 17;
pub const SD_NDISC_OPTION_NEW_ROUTER_PREFIX: u8 = 18;
pub const SD_NDISC_OPTION_LL_ADDRESS: u8 = 19;
pub const SD_NDISC_OPTION_NEIGHBOR_ACKNOWLEDGMENT: u8 = 20;
pub const SD_NDISC_OPTION_PVD_ID_ROUTER: u8 = 21;
pub const SD_NDISC_OPTION_MAP: u8 = 23;
pub const SD_NDISC_OPTION_ROUTE_INFORMATION: u8 = 24;
pub const SD_NDISC_OPTION_RDNSS: u8 = 25;
pub const SD_NDISC_OPTION_FLAGS_EXTENSION: u8 = 26;
pub const SD_NDISC_OPTION_HANDOVER_KEY_REQUEST: u8 = 27;
pub const SD_NDISC_OPTION_HANDOVER_KEY_REPLY: u8 = 28;
pub const SD_NDISC_OPTION_HANDOVER_ASSIST: u8 = 29;
pub const SD_NDISC_OPTION_MOBILE_NODE_ID: u8 = 30;
pub const SD_NDISC_OPTION_DNSSL: u8 = 31;
pub const SD_NDISC_OPTION_PROXY_SIGNATURE: u8 = 32;
pub const SD_NDISC_OPTION_REGISTRATION: u8 = 33;
pub const SD_NDISC_OPTION_6LOWPAN: u8 = 34;
pub const SD_NDISC_OPTION_AUTHORITATIVE_BORDER: u8 = 35;
pub const SD_NDISC_OPTION_6LOWPAN_CAPABILITY: u8 = 36;
pub const SD_NDISC_OPTION_CAPTIVE_PORTAL: u8 = 37;
pub const SD_NDISC_OPTION_PREF64: u8 = 38;
pub const SD_NDISC_OPTION_CRYPTO_ID: u8 = 39;
pub const SD_NDISC_OPTION_NDP_SIGNATURE: u8 = 40;
pub const SD_NDISC_OPTION_RESOURCE_DIRECTORY: u8 = 41;
pub const SD_NDISC_OPTION_CARD_REQUEST: u8 = 138;
pub const SD_NDISC_OPTION_CARD_REPLY: u8 = 139;
pub const SD_NDISC_OPTION_ENCRYPTED_DNS: u8 = 144;

// Route preference, RFC 4191, section 2.1: two bits with a sign.
pub const SD_NDISC_PREFERENCE_MEDIUM: u8 = 0;
pub const SD_NDISC_PREFERENCE_HIGH: u8 = 1;
pub const SD_NDISC_PREFERENCE_RESERVED: u8 = 2;
pub const SD_NDISC_PREFERENCE_LOW: u8 = 3;

pub const ND_ROUTER_SOLICIT: u8 = 133;
pub const ND_ROUTER_ADVERT: u8 = 134;
pub const ND_NEIGHBOR_SOLICIT: u8 = 135;
pub const ND_NEIGHBOR_ADVERT: u8 = 136;
pub const ND_REDIRECT: u8 = 137;

pub const ND_RA_FLAG_MANAGED: u8 = 0x80;
pub const ND_RA_FLAG_OTHER: u8 = 0x40;
pub const ND_RA_FLAG_HOME_AGENT: u8 = 0x20;

// In the byte order of the host, unlike in C.
pub const ND_NA_FLAG_ROUTER: u32 = 0x8000_0000;
pub const ND_NA_FLAG_SOLICITED: u32 = 0x4000_0000;
pub const ND_NA_FLAG_OVERRIDE: u32 = 0x2000_0000;

pub const ND_OPT_PI_FLAG_ONLINK: u8 = 0x80;
pub const ND_OPT_PI_FLAG_AUTO: u8 = 0x40;
