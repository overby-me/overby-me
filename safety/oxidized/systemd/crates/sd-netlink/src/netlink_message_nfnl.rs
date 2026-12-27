//! `netlink-message-nfnl.c`: messages about tables, chains, rules and sets of nftables, and batches of them.
//!
//! Numbers in these are in network byte order, which the functions here see to and [`Message::append_u32`] does not.

use sd_basic::time::Usec;
use sd_basic::{Errno, Result};

use crate::Netlink;
use crate::linux::*;
use crate::netlink_message::{Message, NLMSG_HDRLEN};
use crate::netlink_types_nfnl::*;

/// `struct nfgenmsg`: the family, the version and the ID of the resource.
const NFGENMSG_FAMILY: usize = NLMSG_HDRLEN;
const NFGENMSG_RES_ID: usize = NLMSG_HDRLEN + 2;

pub fn nfproto_is_valid(nfproto: i32) -> bool {
    matches!(
        nfproto,
        NFPROTO_UNSPEC
            | NFPROTO_INET
            | NFPROTO_IPV4
            | NFPROTO_ARP
            | NFPROTO_NETDEV
            | NFPROTO_BRIDGE
            | NFPROTO_IPV6
    )
}

fn subsys_id(m: &Message) -> u16 {
    m.message_type() >> 8
}

impl Message {
    /// `sd_nfnl_message_new()`
    pub fn new_nfnl(
        nl: &Netlink,
        nfproto: i32,
        subsys: u16,
        msg_type: u16,
        flags: u16,
    ) -> Result<Self> {
        // Types below 16 have no subsystem and no header of ours.
        if !nfproto_is_valid(nfproto)
            || msg_type > 0xff
            || (subsys == NFNL_SUBSYS_NONE && msg_type < 16)
        {
            return Err(Errno::EINVAL);
        }
        let mut m = Self::new(nl, subsys << 8 | msg_type, NLM_F_REQUEST | NLM_F_ACK)?;
        m.set_flags(m.flags() | flags)?;
        m.put(NFGENMSG_FAMILY, [nfproto as u8]);
        Ok(m)
    }

    fn set_res_id(&mut self, res_id: u16) {
        self.put(NFGENMSG_RES_ID, res_id.to_be_bytes());
    }

    fn new_batch(nl: &Netlink, subsys: u16, msg_type: u16) -> Result<Self> {
        let mut m = Self::new_nfnl(nl, NFPROTO_UNSPEC, NFNL_SUBSYS_NONE, msg_type, 0)?;
        m.set_res_id(subsys);
        Ok(m)
    }

    fn new_nft(
        nl: &Netlink,
        nfproto: i32,
        (add, new, del): (bool, u16, u16),
        flags: u16,
    ) -> Result<Self> {
        let (msg_type, flags) = if add { (new, flags) } else { (del, 0) };
        Self::new_nfnl(nl, nfproto, NFNL_SUBSYS_NFTABLES, msg_type, flags)
    }

    /// `sd_nfnl_nft_message_new_basechain()`: to add or delete a chain. Only the former needs a type, hook and
    /// priority.
    #[expect(
        clippy::too_many_arguments,
        reason = "these are the properties of a chain"
    )]
    pub fn new_nft_basechain(
        nl: &Netlink,
        add: bool,
        nfproto: i32,
        table: &str,
        chain: &str,
        chain_type: &str,
        hook: u8,
        prio: i32,
    ) -> Result<Self> {
        let mut m = Self::new_nft(
            nl,
            nfproto,
            (add, NFT_MSG_NEWCHAIN, NFT_MSG_DELCHAIN),
            NLM_F_CREATE,
        )?;
        m.append_string(NFTA_CHAIN_TABLE, table)?;
        m.append_string(NFTA_CHAIN_NAME, chain)?;
        if add {
            m.append_string(NFTA_CHAIN_TYPE, chain_type)?;
            m.open_container(NFTA_CHAIN_HOOK)?;
            m.append_u32(NFTA_HOOK_HOOKNUM, u32::from(hook).to_be())?;
            m.append_u32(NFTA_HOOK_PRIORITY, (prio as u32).to_be())?;
            m.close_container()?;
        }
        Ok(m)
    }

    /// `sd_nfnl_nft_message_new_table()`. It is an error, `EEXIST`, to add one that exists. To delete one of the family
    /// `NFPROTO_UNSPEC` deletes all.
    pub fn new_nft_table(nl: &Netlink, add: bool, nfproto: i32, table: &str) -> Result<Self> {
        let types = (add, NFT_MSG_NEWTABLE, NFT_MSG_DELTABLE);
        let mut m = Self::new_nft(nl, nfproto, types, NLM_F_CREATE | NLM_F_EXCL)?;
        m.append_string(NFTA_TABLE_NAME, table)?;
        Ok(m)
    }

    /// `sd_nfnl_nft_message_new_rule()`. What the rule does goes into [`NFTA_RULE_EXPRESSIONS`].
    pub fn new_nft_rule(
        nl: &Netlink,
        add: bool,
        nfproto: i32,
        table: &str,
        chain: &str,
    ) -> Result<Self> {
        let mut m = Self::new_nft(
            nl,
            nfproto,
            (add, NFT_MSG_NEWRULE, NFT_MSG_DELRULE),
            NLM_F_CREATE,
        )?;
        m.append_string(NFTA_RULE_TABLE, table)?;
        m.append_string(NFTA_RULE_CHAIN, chain)?;
        Ok(m)
    }

    /// `sd_nfnl_nft_message_new_set()`. The ID and the length of the keys only matter for a new set.
    pub fn new_nft_set(
        nl: &Netlink,
        add: bool,
        nfproto: i32,
        table: &str,
        set_name: &str,
        set_id: u32,
        klen: u32,
    ) -> Result<Self> {
        let mut m = Self::new_nft(
            nl,
            nfproto,
            (add, NFT_MSG_NEWSET, NFT_MSG_DELSET),
            NLM_F_CREATE,
        )?;
        m.append_string(NFTA_SET_TABLE, table)?;
        m.append_string(NFTA_SET_NAME, set_name)?;
        if add {
            // Any number will do, so upstream does not care about the byte order.
            m.append_u32(NFTA_SET_ID, set_id.wrapping_add(1))?;
            m.append_u32(NFTA_SET_KEY_LEN, klen.to_be())?;
        }
        Ok(m)
    }

    /// `sd_nfnl_nft_message_new_setelems()`. The elements go into [`NFTA_SET_ELEM_LIST_ELEMENTS`].
    pub fn new_nft_setelems(
        nl: &Netlink,
        add: bool,
        nfproto: i32,
        table: &str,
        set_name: &str,
    ) -> Result<Self> {
        let types = (add, NFT_MSG_NEWSETELEM, NFT_MSG_DELSETELEM);
        let mut m = Self::new_nft(nl, nfproto, types, NLM_F_CREATE)?;
        m.append_string(NFTA_SET_ELEM_LIST_TABLE, table)?;
        m.append_string(NFTA_SET_ELEM_LIST_SET, set_name)?;
        Ok(m)
    }

    /// `sd_nfnl_nft_message_append_setelem()`: maps have data beside the key. Leaves the message as it was on failure.
    pub fn append_nft_setelem(
        &mut self,
        index: u16,
        key: &[u8],
        data: Option<&[u8]>,
        flags: u32,
    ) -> Result {
        self.open_array(index)?;
        let depth = self.depth();
        self.append_nft_setelem_content(key, data, flags)
            .inspect_err(|_| {
                // A container in the element may still be open.
                self.close_containers(depth);
                let _ = self.cancel_array();
            })?;
        self.close_container()
    }

    fn append_nft_setelem_content(
        &mut self,
        key: &[u8],
        data: Option<&[u8]>,
        flags: u32,
    ) -> Result {
        self.append_container_data(NFTA_SET_ELEM_KEY, NFTA_DATA_VALUE, key)?;
        if let Some(data) = data {
            self.append_container_data(NFTA_SET_ELEM_DATA, NFTA_DATA_VALUE, data)?;
        }
        if flags != 0 {
            self.append_u32(NFTA_SET_ELEM_FLAGS, flags.to_be())?;
        }
        Ok(())
    }
}

impl Netlink {
    /// Returns what has to be in front of the messages and behind them, and the serials of all.
    pub(crate) fn nfnl_seal_batch(
        &self,
        messages: &mut [Message],
    ) -> Result<(Message, Message, Vec<u32>)> {
        let subsys = messages.first().map(subsys_id).ok_or(Errno::EINVAL)?;

        let mut batch_begin = Message::new_batch(self, subsys, NFNL_MSG_BATCH_BEGIN)?;
        let begin = self.seal_message(&mut batch_begin);
        let mut serials = vec![begin];
        for m in &mut *messages {
            if subsys_id(m) != subsys {
                return Err(Errno::EINVAL);
            }
            serials.push(self.seal_message(m));
            // The kernel seems to accept any number.
            m.set_res_id(begin as u16);
        }
        let mut batch_end = Message::new_batch(self, subsys, NFNL_MSG_BATCH_END)?;
        serials.push(self.seal_message(&mut batch_end));
        Ok((batch_begin, batch_end, serials))
    }

    /// `sd_nfnl_send_batch()`: the kernel does all of it or nothing. Returns the serials of the beginning, all
    /// messages, and the end.
    pub fn nfnl_send_batch(&self, messages: &mut [Message]) -> Result<Vec<u32>> {
        self.check_pid()?;
        let (batch_begin, batch_end, serials) = self.nfnl_seal_batch(messages)?;
        self.write_messages(
            [&batch_begin]
                .into_iter()
                .chain(&*messages)
                .chain([&batch_end]),
        )?;
        Ok(serials)
    }

    /// `sd_nfnl_call_batch()`: also waits for what the kernel says, and returns the first error.
    pub fn nfnl_call_batch(&self, messages: &mut [Message], timeout: Usec) -> Result {
        let serials = self.nfnl_send_batch(messages)?;
        let [begin, body @ .., end] = &*serials else {
            return Err(Errno::EINVAL);
        };
        let mut begin_was_read = false;
        let mut r = Ok(());
        for serial in body {
            if r.is_err() {
                // After an error there may be no replies to the other messages.
                let _ = self.ignore_serial(*serial, timeout);
                continue;
            }
            r = self.read(*serial, timeout).map(drop);
            if r == Err(Errno::ETIMEDOUT) {
                // Some errors, such as missing privileges, are in the reply to the beginning of the batch.
                if let Err(e) = self.read(*begin, timeout) {
                    r = Err(e);
                }
                begin_was_read = true;
            }
        }
        if !begin_was_read {
            let _ = self.ignore_serial(*begin, timeout);
        }
        let _ = self.ignore_serial(*end, timeout);
        r
    }
}
