//! `netlink-types-nfnl.c`: the attributes of `NETLINK_NETFILTER`, of which we only know nftables.

use crate::linux::{NFNL_SUBSYS_NFTABLES, NFNL_SUBSYS_NONE};
use crate::netlink_types::Policy::{self, *};
use crate::netlink_types::{PolicySet, PolicySetUnionByString};

static NFNL_EXPR_DATA: PolicySetUnionByString = PolicySetUnionByString {
    match_attribute: NFTA_EXPR_NAME,
    elements: &[
        ("bitwise", &NFNL_NFT_EXPR_BITWISE),
        ("cmp", &NFNL_NFT_EXPR_CMP),
        ("fib", &NFNL_NFT_EXPR_FIB),
        ("lookup", &NFNL_NFT_EXPR_LOOKUP),
        ("masq", &NFNL_NFT_EXPR_MASQ),
        ("meta", &NFNL_NFT_EXPR_META),
        ("nat", &NFNL_NFT_EXPR_NAT),
        ("payload", &NFNL_NFT_EXPR_PAYLOAD),
    ],
};

policies! {
    NFNL_NFT_TABLE = {
        NFTA_TABLE_NAME = 1 => String(255),
        NFTA_TABLE_FLAGS = 2 => U32,
    }
    NFNL_NFT_CHAIN_HOOK = {
        NFTA_HOOK_HOOKNUM = 1 => U32,
        NFTA_HOOK_PRIORITY = 2 => U32,
        NFTA_HOOK_DEV = 3 => String(15),
    }
    NFNL_NFT_CHAIN = {
        NFTA_CHAIN_TABLE = 1 => String(255),
        NFTA_CHAIN_NAME = 3 => String(255),
        NFTA_CHAIN_HOOK = 4 => Nested(&NFNL_NFT_CHAIN_HOOK, 0),
        NFTA_CHAIN_TYPE = 7 => String(16),
        NFTA_CHAIN_FLAGS = 10 => U32,
    }
    NFNL_NFT_EXPR_META = {
        NFTA_META_DREG = 1 => U32,
        NFTA_META_KEY = 2 => U32,
        NFTA_META_SREG = 3 => U32,
    }
    NFNL_NFT_EXPR_PAYLOAD = {
        NFTA_PAYLOAD_DREG = 1 => U32,
        NFTA_PAYLOAD_BASE = 2 => U32,
        NFTA_PAYLOAD_OFFSET = 3 => U32,
        NFTA_PAYLOAD_LEN = 4 => U32,
    }
    NFNL_NFT_EXPR_NAT = {
        NFTA_NAT_TYPE = 1 => U32,
        NFTA_NAT_FAMILY = 2 => U32,
        NFTA_NAT_REG_ADDR_MIN = 3 => U32,
        NFTA_NAT_REG_ADDR_MAX = 4 => U32,
        NFTA_NAT_REG_PROTO_MIN = 5 => U32,
        NFTA_NAT_REG_PROTO_MAX = 6 => U32,
        NFTA_NAT_FLAGS = 7 => U32,
    }
    NFNL_NFT_DATA = {
        NFTA_DATA_VALUE = 1 => Binary,
    }
    NFNL_NFT_EXPR_BITWISE = {
        NFTA_BITWISE_SREG = 1 => U32,
        NFTA_BITWISE_DREG = 2 => U32,
        NFTA_BITWISE_LEN = 3 => U32,
        NFTA_BITWISE_MASK = 4 => Nested(&NFNL_NFT_DATA, 0),
        NFTA_BITWISE_XOR = 5 => Nested(&NFNL_NFT_DATA, 0),
    }
    NFNL_NFT_EXPR_CMP = {
        NFTA_CMP_SREG = 1 => U32,
        NFTA_CMP_OP = 2 => U32,
        NFTA_CMP_DATA = 3 => Nested(&NFNL_NFT_DATA, 0),
    }
    NFNL_NFT_EXPR_FIB = {
        NFTA_FIB_DREG = 1 => U32,
        NFTA_FIB_RESULT = 2 => U32,
        NFTA_FIB_FLAGS = 3 => U32,
    }
    NFNL_NFT_EXPR_LOOKUP = {
        NFTA_LOOKUP_SET = 1 => String(0),
        NFTA_LOOKUP_SREG = 2 => U32,
        NFTA_LOOKUP_DREG = 3 => U32,
        NFTA_LOOKUP_FLAGS = 5 => U32,
    }
    NFNL_NFT_EXPR_MASQ = {
        NFTA_MASQ_FLAGS = 1 => U32,
        NFTA_MASQ_REG_PROTO_MIN = 2 => U32,
        NFTA_MASQ_REG_PROTO_MAX = 3 => U32,
    }
    NFNL_NFT_RULE_EXPR = {
        NFTA_EXPR_NAME = 1 => String(16),
        NFTA_EXPR_DATA = 2 => NestedUnionByString(&NFNL_EXPR_DATA),
    }
    NFNL_NFT_RULE = {
        NFTA_RULE_TABLE = 1 => String(255),
        NFTA_RULE_CHAIN = 2 => String(255),
        NFTA_RULE_EXPRESSIONS = 4 => Nested(&NFNL_NFT_RULE_EXPR, 0),
    }
    NFNL_NFT_SET = {
        NFTA_SET_TABLE = 1 => String(255),
        NFTA_SET_NAME = 2 => String(255),
        NFTA_SET_FLAGS = 3 => U32,
        NFTA_SET_KEY_TYPE = 4 => U32,
        NFTA_SET_KEY_LEN = 5 => U32,
        NFTA_SET_DATA_TYPE = 6 => U32,
        NFTA_SET_DATA_LEN = 7 => U32,
        NFTA_SET_POLICY = 8 => U32,
        NFTA_SET_ID = 10 => U32,
    }
    NFNL_NFT_SETELEM = {
        NFTA_SET_ELEM_KEY = 1 => Nested(&NFNL_NFT_DATA, 0),
        NFTA_SET_ELEM_DATA = 2 => Nested(&NFNL_NFT_DATA, 0),
        NFTA_SET_ELEM_FLAGS = 3 => U32,
    }
    NFNL_NFT_SETELEM_LIST = {
        NFTA_SET_ELEM_LIST_TABLE = 1 => String(255),
        NFTA_SET_ELEM_LIST_SET = 2 => String(255),
        NFTA_SET_ELEM_LIST_ELEMENTS = 3 => Nested(&NFNL_NFT_SETELEM, 0),
    }
    // The headers are `struct nfgenmsg`.
    NFNL_NFT = {
        NFT_MSG_NEWTABLE = 0 => Nested(&NFNL_NFT_TABLE, 4),
        NFT_MSG_DELTABLE = 2 => Nested(&NFNL_NFT_TABLE, 4),
        NFT_MSG_NEWCHAIN = 3 => Nested(&NFNL_NFT_CHAIN, 4),
        NFT_MSG_DELCHAIN = 5 => Nested(&NFNL_NFT_CHAIN, 4),
        NFT_MSG_NEWRULE = 6 => Nested(&NFNL_NFT_RULE, 4),
        NFT_MSG_DELRULE = 8 => Nested(&NFNL_NFT_RULE, 4),
        NFT_MSG_NEWSET = 9 => Nested(&NFNL_NFT_SET, 4),
        NFT_MSG_DELSET = 11 => Nested(&NFNL_NFT_SET, 4),
        NFT_MSG_NEWSETELEM = 12 => Nested(&NFNL_NFT_SETELEM_LIST, 4),
        NFT_MSG_DELSETELEM = 14 => Nested(&NFNL_NFT_SETELEM_LIST, 4),
    }
    NFNL_MSG_BATCH = {
        NFNL_BATCH_GENID = 1 => U32,
    }
    NFNL_NONE = {
        NFNL_MSG_BATCH_BEGIN = 16 => Nested(&NFNL_MSG_BATCH, 4),
        NFNL_MSG_BATCH_END = 17 => Nested(&NFNL_MSG_BATCH, 4),
    }
}

/// The elements of the list in [`NFTA_RULE_EXPRESSIONS`].
pub const NFTA_LIST_ELEM: u16 = 1;

/// The type of a message is the subsystem and the type in that.
pub(crate) fn nfnl_get_policy(nlmsg_type: u16) -> Option<Policy> {
    let subsys = match nlmsg_type >> 8 {
        NFNL_SUBSYS_NONE => &NFNL_NONE,
        NFNL_SUBSYS_NFTABLES => &NFNL_NFT,
        _ => return None,
    };
    subsys.get(nlmsg_type & 0xff)
}
