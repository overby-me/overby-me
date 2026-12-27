//! `netlink-message.c`: building messages and reading them.

use std::collections::BTreeMap;
use std::mem::discriminant;
use std::net::{IpAddr, SocketAddr};

use sd_basic::ether_addr_util::{ETH_ALEN, EtherAddr, HW_ADDR_MAX_SIZE, HwAddrData};
use sd_basic::memory_util::page_size;
use sd_basic::{Errno, Result, log_debug};

use crate::Netlink;
use crate::linux::{NLM_F_ACK_TLVS, NLM_F_CAPPED, NLM_F_DUMP};
use crate::netlink_types::{
    EMPTY, ERROR, NLMSG_DONE, NLMSG_ERROR, NLMSGERR_SIZE, Policy, PolicySet,
    netlink_get_policy_set_and_header_size,
};
use crate::netlink_types_rtnl::*;

/// `struct nlmsghdr`
pub(crate) const NLMSG_HDRLEN: usize = 16;
/// `struct rtattr`
pub(crate) const RTA_HDRLEN: usize = 4;
/// `NLMSG_ALIGNTO` and `RTA_ALIGNTO`
pub(crate) const ALIGNTO: usize = 4;

const NLA_F_NESTED: u16 = 1 << 15;
const NLA_F_NET_BYTEORDER: u16 = 1 << 14;
const NLA_TYPE_MASK: u16 = !(NLA_F_NESTED | NLA_F_NET_BYTEORDER);

const CONTAINER_DEPTH: usize = 32;

/// `struct ifa_cacheinfo`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IfaCacheinfo {
    /// In seconds.
    pub preferred: u32,
    pub valid: u32,
    /// In hundredths of seconds.
    pub cstamp: u32,
    pub tstamp: u32,
}

#[derive(Clone, Copy)]
struct Attribute {
    offset: usize,
    net_byteorder: bool,
}

struct Container {
    policy_set: &'static PolicySet,
    /// Where the attribute of the container is in the message, while it is being built.
    offset: usize,
    /// What is in the container, once it is being read.
    attributes: BTreeMap<u16, Attribute>,
}

impl Container {
    fn new(policy_set: &'static PolicySet, offset: usize) -> Self {
        Self {
            policy_set,
            offset,
            attributes: BTreeMap::new(),
        }
    }
}

/// A message that is being built, or once it was sent, received or [rewound](Self::rewind), read.
pub struct Message {
    pub(crate) protocol: i32,
    /// 0 for replies.
    pub(crate) multicast_group: u32,
    /// With the header, which is always there and complete.
    data: Vec<u8>,
    /// The first is the message itself, the last is where attributes are added to or read from.
    containers: Vec<Container>,
    sealed: bool,
}

/// The kernel does not accept larger messages.
pub(crate) fn max_size() -> usize {
    page_size().min(8192)
}

fn take<const N: usize>(data: &[u8], at: usize) -> Option<[u8; N]> {
    data.get(at..at + N)?.try_into().ok()
}

fn u16_at(data: &[u8], at: usize) -> u16 {
    take(data, at).map_or(0, u16::from_ne_bytes)
}

fn u32_at(data: &[u8], at: usize) -> u32 {
    take(data, at).map_or(0, u32::from_ne_bytes)
}

/// Strings end at the first NUL, and there has to be one.
fn parse_string(data: &[u8]) -> Result<String> {
    let end = data.iter().position(|b| *b == 0).ok_or(Errno::EIO)?;
    String::from_utf8(data[..end].to_vec())
        .ok()
        .ok_or(Errno::EBADMSG)
}

/// The attributes in `data` from `at` to `end`: type with flags, offset and size.
pub(crate) fn attributes(
    data: &[u8],
    mut at: usize,
    end: usize,
) -> impl Iterator<Item = (u16, usize, usize)> + '_ {
    std::iter::from_fn(move || {
        if at + RTA_HDRLEN > end {
            return None;
        }
        let (offset, len) = (at, usize::from(u16_at(data, at)));
        if len < RTA_HDRLEN || at + len > end {
            return None;
        }
        at += len.next_multiple_of(ALIGNTO);
        Some((u16_at(data, offset + 2), offset, len))
    })
}

macro_rules! integers {
    ($($append:ident, $read:ident: $type:ty, $policy:ident;)*) => {
        $(pub fn $append(&mut self, attr_type: u16, data: $type) -> Result {
            self.check_append(attr_type, Policy::$policy)?;
            self.append_data(attr_type, &data.to_ne_bytes())
        }

        pub fn $read(&self, attr_type: u16) -> Result<$type> {
            self.check_type(attr_type, Policy::$policy)?;
            let (data, net_byteorder) = self.read_exact(attr_type)?;
            Ok(if net_byteorder { <$type>::from_be_bytes(data) } else { <$type>::from_ne_bytes(data) })
        })*
    };
}

impl Message {
    pub(crate) fn new_full(
        nl: &Netlink,
        nlmsg_type: u16,
        nlmsg_flags: u16,
        policy_set: &'static PolicySet,
        header_size: usize,
    ) -> Self {
        let size = NLMSG_HDRLEN + header_size.next_multiple_of(ALIGNTO);
        let mut m = Self {
            protocol: nl.protocol(),
            multicast_group: 0,
            data: vec![0; size],
            containers: vec![Container::new(policy_set, 0)],
            sealed: false,
        };
        m.put(0, (size as u32).to_ne_bytes());
        m.put(4, nlmsg_type.to_ne_bytes());
        m.put(6, nlmsg_flags.to_ne_bytes());
        m
    }

    pub(crate) fn new(nl: &Netlink, nlmsg_type: u16, nlmsg_flags: u16) -> Result<Self> {
        let (policy_set, header_size) =
            netlink_get_policy_set_and_header_size(nl, nlmsg_type, nlmsg_flags)?;
        Ok(Self::new_full(
            nl,
            nlmsg_type,
            nlmsg_flags,
            policy_set,
            header_size,
        ))
    }

    /// Takes over what was received, which has a complete header and the size that this says.
    pub(crate) fn new_received(nl: &Netlink, data: &[u8], multicast_group: u32) -> Result<Self> {
        let mut m = Self {
            protocol: nl.protocol(),
            multicast_group,
            data: data.to_vec(),
            containers: vec![Container::new(&EMPTY, 0)],
            sealed: true,
        };
        m.rewind(nl)?;
        Ok(m)
    }

    /// Changes the header, which every message has.
    pub(crate) fn put<const N: usize>(&mut self, at: usize, bytes: [u8; N]) {
        self.data[at..at + N].copy_from_slice(&bytes);
    }

    /// Reads from the header.
    pub(crate) fn get<const N: usize>(&self, at: usize) -> [u8; N] {
        take(&self.data, at).unwrap_or([0; N])
    }

    /// `message_new_synthetic_error()`: what the kernel would say if it refused the request with this serial.
    pub(crate) fn new_synthetic_error(nl: &Netlink, error: Errno, serial: u32) -> Self {
        let mut m = Self::new_full(nl, NLMSG_ERROR, 0, &ERROR, NLMSGERR_SIZE);
        m.put(NLMSG_HDRLEN, (-(error as i32)).to_ne_bytes());
        m.seal(serial);
        m
    }

    /// Whether this is a notification, `sd_netlink_message_is_broadcast()`.
    pub fn is_broadcast(&self) -> bool {
        self.multicast_group != 0
    }

    pub(crate) fn serial(&self) -> u32 {
        u32_at(&self.data, 8)
    }

    /// All of it, as it is sent.
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// `sd_netlink_message_get_type()`
    pub fn message_type(&self) -> u16 {
        u16_at(&self.data, 4)
    }

    pub(crate) fn flags(&self) -> u16 {
        u16_at(&self.data, 6)
    }

    pub fn set_flags(&mut self, flags: u16) -> Result {
        if flags == 0 {
            return Err(Errno::EINVAL);
        }
        self.put(6, flags.to_ne_bytes());
        Ok(())
    }

    pub fn set_request_dump(&mut self, dump: bool) -> Result {
        if self.protocol == libc::NETLINK_ROUTE
            && !matches!(
                self.message_type(),
                RTM_GETLINK
                    | RTM_GETLINKPROP
                    | RTM_GETADDR
                    | RTM_GETROUTE
                    | RTM_GETNEIGH
                    | RTM_GETRULE
                    | RTM_GETADDRLABEL
                    | RTM_GETNEXTHOP
                    | RTM_GETQDISC
                    | RTM_GETTCLASS
            )
        {
            return Err(Errno::EINVAL);
        }
        let flags = if dump {
            self.flags() | NLM_F_DUMP
        } else {
            self.flags() & !NLM_F_DUMP
        };
        self.put(6, flags.to_ne_bytes());
        Ok(())
    }

    pub(crate) fn seal(&mut self, serial: u32) {
        self.put(8, serial.to_ne_bytes());
        self.sealed = true;
    }

    pub(crate) fn is_sealed(&self) -> bool {
        self.sealed
    }

    fn current(&self) -> &Container {
        // There is always one, see close_container() and exit_container().
        &self.containers[self.containers.len() - 1]
    }

    fn policy(&self, attr_type: u16) -> Result<Policy> {
        self.current()
            .policy_set
            .get(attr_type)
            .ok_or(Errno::EOPNOTSUPP)
    }

    /// `message_attribute_has_type()`
    fn check_type(&self, attr_type: u16, expected: Policy) -> Result {
        if discriminant(&self.policy(attr_type)?) != discriminant(&expected) {
            return Err(Errno::EINVAL);
        }
        Ok(())
    }

    fn check_unsealed(&self) -> Result {
        if self.sealed {
            Err(Errno::EPERM)
        } else {
            Ok(())
        }
    }

    fn check_append(&self, attr_type: u16, expected: Policy) -> Result {
        self.check_unsealed()?;
        self.check_type(attr_type, expected)
    }

    // Building.

    /// Returns where the attribute is. Leaves the message as it was on failure.
    fn add_rtattr(&mut self, attr_type: u16, data: &[u8]) -> Result<usize> {
        self.check_unsealed()?;
        let space = (RTA_HDRLEN + data.len()).next_multiple_of(ALIGNTO);
        let (offset, size) = (self.data.len(), self.data.len() + space);
        if size > max_size() {
            return Err(Errno::ENOBUFS);
        }

        self.data
            .extend(((RTA_HDRLEN + data.len()) as u16).to_ne_bytes());
        self.data.extend(attr_type.to_ne_bytes());
        self.data.extend(data);
        self.data.resize(size, 0);

        for i in 1..self.containers.len() {
            let at = self.containers[i].offset;
            let len = u16_at(&self.data, at) + space as u16;
            self.put(at, len.to_ne_bytes());
        }
        self.put(0, (size as u32).to_ne_bytes());
        Ok(offset)
    }

    pub fn append_data(&mut self, attr_type: u16, data: &[u8]) -> Result {
        self.add_rtattr(attr_type, data).map(drop)
    }

    pub fn append_container_data(
        &mut self,
        container_type: u16,
        attr_type: u16,
        data: &[u8],
    ) -> Result {
        self.open_container(container_type)?;
        self.append_data(attr_type, data)?;
        self.close_container()
    }

    pub fn append_string(&mut self, attr_type: u16, data: &str) -> Result {
        self.check_unsealed()?;
        let Policy::String(size) = self.policy(attr_type)? else {
            return Err(Errno::EINVAL);
        };
        if (size > 0 && data.len() > size) || data.contains('\0') {
            return Err(Errno::EINVAL);
        }
        self.append_data(attr_type, &[data.as_bytes(), b"\0"].concat())
    }

    pub fn append_strv<T: AsRef<str>>(&mut self, attr_type: u16, data: &[T]) -> Result {
        self.check_append(attr_type, Policy::String(0))?;
        data.iter()
            .try_for_each(|s| self.append_string(attr_type, s.as_ref()))
    }

    pub fn append_flag(&mut self, attr_type: u16) -> Result {
        self.check_append(attr_type, Policy::Flag)?;
        self.append_data(attr_type, &[])
    }

    integers! {
        append_u8, read_u8: u8, U8;
        append_u16, read_u16: u16, U16;
        append_u32, read_u32: u32, U32;
        append_u64, read_u64: u64, U64;
        append_s8, read_s8: i8, S8;
        append_s16, read_s16: i16, S16;
        append_s32, read_s32: i32, S32;
        append_s64, read_s64: i64, S64;
    }

    /// `netlink_message_append_in_addr_union()`
    pub fn append_in_addr(&mut self, attr_type: u16, data: IpAddr) -> Result {
        self.check_append(attr_type, Policy::InAddr)?;
        match data {
            IpAddr::V4(a) => self.append_data(attr_type, &a.octets()),
            IpAddr::V6(a) => self.append_data(attr_type, &a.octets()),
        }
    }

    /// `netlink_message_append_sockaddr_union()`
    pub fn append_sockaddr(&mut self, attr_type: u16, data: SocketAddr) -> Result {
        self.check_append(attr_type, Policy::Sockaddr)?;
        let mut sa = Vec::with_capacity(28);
        match data {
            SocketAddr::V4(a) => {
                sa.extend((libc::AF_INET as u16).to_ne_bytes());
                sa.extend(a.port().to_be_bytes());
                sa.extend(a.ip().octets());
                sa.extend([0; 8]);
            }
            SocketAddr::V6(a) => {
                sa.extend((libc::AF_INET6 as u16).to_ne_bytes());
                sa.extend(a.port().to_be_bytes());
                sa.extend(a.flowinfo().to_ne_bytes());
                sa.extend(a.ip().octets());
                sa.extend(a.scope_id().to_ne_bytes());
            }
        }
        self.append_data(attr_type, &sa)
    }

    pub fn append_ether_addr(&mut self, attr_type: u16, data: &EtherAddr) -> Result {
        self.check_append(attr_type, Policy::EtherAddr)?;
        self.append_data(attr_type, data)
    }

    pub fn append_hw_addr(&mut self, attr_type: u16, data: &HwAddrData) -> Result {
        self.check_unsealed()?;
        if data.bytes().is_empty() {
            return Err(Errno::EINVAL);
        }
        self.check_type(attr_type, Policy::EtherAddr)?;
        self.append_data(attr_type, data.bytes())
    }

    pub fn append_cache_info(&mut self, attr_type: u16, info: &IfaCacheinfo) -> Result {
        self.check_append(attr_type, Policy::CacheInfo)?;
        let fields = [info.preferred, info.valid, info.cstamp, info.tstamp];
        self.append_data(attr_type, fields.map(u32::to_ne_bytes).as_flattened())
    }

    fn check_depth(&self, error: Errno) -> Result {
        if self.containers.len() >= CONTAINER_DEPTH {
            Err(error)
        } else {
            Ok(())
        }
    }

    /// What is appended from now on goes into the container, until [`Self::close_container`].
    pub fn open_container(&mut self, attr_type: u16) -> Result {
        self.check_unsealed()?;
        self.check_depth(Errno::ERANGE)?;
        let (policy_set, size) = match self.policy(attr_type)? {
            Policy::Nested(set, size) => (set, size),
            Policy::NestedUnionByFamily(sets) => (
                sets.get(self.rtnl_get_family()?).ok_or(Errno::EOPNOTSUPP)?,
                0,
            ),
            _ => return Err(Errno::EINVAL),
        };
        let offset = self.add_rtattr(attr_type | NLA_F_NESTED, &vec![0; size])?;
        self.containers.push(Container::new(policy_set, offset));
        Ok(())
    }

    /// Also appends the attribute with `key`, which says what the container has.
    pub fn open_container_union(&mut self, attr_type: u16, key: &str) -> Result {
        self.check_unsealed()?;
        self.check_depth(Errno::ERANGE)?;
        let Policy::NestedUnionByString(sets) = self.policy(attr_type)? else {
            return Err(Errno::EINVAL);
        };
        let policy_set = sets.get(key).ok_or(Errno::EOPNOTSUPP)?;
        self.append_string(sets.match_attribute, key)?;
        let offset = self.add_rtattr(attr_type | NLA_F_NESTED, &[])?;
        self.containers.push(Container::new(policy_set, offset));
        Ok(())
    }

    pub fn close_container(&mut self) -> Result {
        self.check_unsealed()?;
        self.leave()
    }

    fn leave(&mut self) -> Result {
        if self.containers.len() < 2 {
            return Err(Errno::EINVAL);
        }
        self.containers.pop();
        Ok(())
    }

    /// An element of a container that has any number of them. The attributes in it are those of the container.
    pub fn open_array(&mut self, attr_type: u16) -> Result {
        self.check_unsealed()?;
        self.check_depth(Errno::ERANGE)?;
        let policy_set = self.current().policy_set;
        let offset = self.add_rtattr(attr_type | NLA_F_NESTED, &[])?;
        self.containers.push(Container::new(policy_set, offset));
        Ok(())
    }

    /// Drops the element that was opened last, with all that is in it.
    pub fn cancel_array(&mut self) -> Result {
        self.check_unsealed()?;
        if self.containers.len() < 3 {
            return Err(Errno::EINVAL);
        }
        let offset = self.current().offset;
        let len = (self.data.len() - offset) as u16;
        self.containers.pop();
        for i in 1..self.containers.len() {
            let at = self.containers[i].offset;
            let rest = u16_at(&self.data, at) - len;
            self.put(at, rest.to_ne_bytes());
        }
        self.data.truncate(offset);
        self.put(0, (offset as u32).to_ne_bytes());
        Ok(())
    }

    /// How many containers are open, counting the message itself.
    pub(crate) fn depth(&self) -> usize {
        self.containers.len()
    }

    /// Closes containers until there are as many as [`Self::depth`] said.
    pub(crate) fn close_containers(&mut self, depth: usize) {
        self.containers.truncate(depth.max(1));
    }

    // Reading.

    /// `ENODATA` if there is no such attribute. Of several ones the last counts.
    fn read_internal(&self, attr_type: u16) -> Result<(&[u8], bool)> {
        if !self.sealed {
            return Err(Errno::EPERM);
        }
        let a = self
            .current()
            .attributes
            .get(&attr_type)
            .ok_or(Errno::ENODATA)?;
        let len = usize::from(u16_at(&self.data, a.offset));
        let data = self
            .data
            .get(a.offset + RTA_HDRLEN..a.offset + len)
            .ok_or(Errno::EBADMSG)?;
        Ok((data, a.net_byteorder))
    }

    fn read_exact<const N: usize>(&self, attr_type: u16) -> Result<([u8; N], bool)> {
        let (data, net_byteorder) = self.read_internal(attr_type)?;
        match data.try_into() {
            Ok(data) => Ok((data, net_byteorder)),
            Err(_) if data.len() > N => Err(Errno::ENOBUFS),
            Err(_) => Err(Errno::EIO),
        }
    }

    /// The bytes of an attribute of any type.
    pub fn read_data(&self, attr_type: u16) -> Result<&[u8]> {
        self.read_internal(attr_type).map(|a| a.0)
    }

    /// `sd_netlink_message_read()`: the bytes of an attribute of any type for a structure of this size, with zeros for
    /// the fields that an older kernel does not know. `ENOBUFS` if it is larger.
    pub fn read<const N: usize>(&self, attr_type: u16) -> Result<[u8; N]> {
        let data = self.read_data(attr_type)?;
        let mut bytes = [0; N];
        bytes
            .get_mut(..data.len())
            .ok_or(Errno::ENOBUFS)?
            .copy_from_slice(data);
        Ok(bytes)
    }

    pub fn read_string(&self, attr_type: u16) -> Result<String> {
        self.check_type(attr_type, Policy::String(0))?;
        parse_string(self.read_data(attr_type)?)
    }

    /// All strings of this type in a container, without entering that.
    pub fn read_strv(&self, container_type: u16, attr_type: u16) -> Result<Vec<String>> {
        let Policy::Nested(policy_set, _) = self.policy(container_type)? else {
            return Err(Errno::EINVAL);
        };
        match policy_set.get(attr_type) {
            None => return Err(Errno::EOPNOTSUPP),
            Some(Policy::String(_)) => {}
            Some(_) => return Err(Errno::EINVAL),
        }
        let data = self.read_data(container_type)?;
        attributes(data, 0, data.len())
            .filter(|(t, ..)| t & NLA_TYPE_MASK == attr_type)
            .map(|(_, offset, len)| parse_string(&data[offset + RTA_HDRLEN..offset + len]))
            .collect()
    }

    /// Whether the flag is set.
    pub fn has_flag(&self, attr_type: u16) -> Result<bool> {
        self.check_type(attr_type, Policy::Flag)?;
        match self.read_internal(attr_type) {
            Err(Errno::ENODATA) => Ok(false),
            r => r.map(|_| true),
        }
    }

    pub fn read_ether_addr(&self, attr_type: u16) -> Result<EtherAddr> {
        self.check_type(attr_type, Policy::EtherAddr)?;
        Ok(self.read_exact::<ETH_ALEN>(attr_type)?.0)
    }

    pub fn read_hw_addr(&self, attr_type: u16) -> Result<HwAddrData> {
        self.check_type(attr_type, Policy::EtherAddr)?;
        let data = self.read_data(attr_type)?;
        if data.len() > HW_ADDR_MAX_SIZE {
            return Err(Errno::ENOBUFS);
        }
        HwAddrData::new(data)
    }

    pub fn read_cache_info(&self, attr_type: u16) -> Result<IfaCacheinfo> {
        self.check_type(attr_type, Policy::CacheInfo)?;
        let (data, _) = self.read_exact::<16>(attr_type)?;
        let [preferred, valid, cstamp, tstamp] = [0, 4, 8, 12].map(|at| u32_at(&data, at));
        Ok(IfaCacheinfo {
            preferred,
            valid,
            cstamp,
            tstamp,
        })
    }

    /// `netlink_message_read_in_addr_union()`
    pub fn read_in_addr(&self, attr_type: u16, family: i32) -> Result<IpAddr> {
        self.check_type(attr_type, Policy::InAddr)?;
        match family {
            libc::AF_INET => Ok(IpAddr::from(self.read_exact::<4>(attr_type)?.0)),
            libc::AF_INET6 => Ok(IpAddr::from(self.read_exact::<16>(attr_type)?.0)),
            _ => Err(Errno::EINVAL),
        }
    }

    fn container_parse(&self, at: usize, end: usize) -> BTreeMap<u16, Attribute> {
        let mut found = BTreeMap::new();
        for (attr_type, offset, _) in attributes(&self.data, at, end) {
            let a = Attribute {
                offset,
                net_byteorder: attr_type & NLA_F_NET_BYTEORDER != 0,
            };
            if found.insert(attr_type & NLA_TYPE_MASK, a).is_some() {
                log_debug!("sd-netlink: message parse - overwriting repeated attribute");
            }
        }
        found
    }

    fn enter(&mut self, attr_type: u16, policy_set: &'static PolicySet) -> Result {
        let len = self.read_data(attr_type)?.len();
        let at = self
            .current()
            .attributes
            .get(&attr_type)
            .map_or(0, |a| a.offset)
            + RTA_HDRLEN;
        let attributes = self.container_parse(at, at + len);
        self.containers.push(Container {
            policy_set,
            offset: 0,
            attributes,
        });
        Ok(())
    }

    /// What is read from now on is what the container has, until [`Self::exit_container`].
    pub fn enter_container(&mut self, attr_type: u16) -> Result {
        self.check_depth(Errno::EINVAL)?;
        let policy_set = match self.policy(attr_type)? {
            Policy::Nested(set, _) => Some(set),
            Policy::NestedUnionByString(sets) => sets.get(&self.read_string(sets.match_attribute)?),
            Policy::NestedUnionByFamily(sets) => sets.get(self.rtnl_get_family()?),
            _ => return Err(Errno::EINVAL),
        };
        self.enter(attr_type, policy_set.ok_or(Errno::EOPNOTSUPP)?)
    }

    /// The counterpart of [`Self::open_array`].
    pub fn enter_array(&mut self, attr_type: u16) -> Result {
        self.check_depth(Errno::EINVAL)?;
        self.enter(attr_type, self.current().policy_set)
    }

    pub fn exit_container(&mut self) -> Result {
        if !self.sealed {
            return Err(Errno::EINVAL);
        }
        self.leave()
    }

    /// The highest number of an attribute in the container.
    pub fn max_attribute(&self) -> u16 {
        self.current()
            .attributes
            .last_key_value()
            .map_or(0, |a| *a.0)
    }

    /// This also goes for the message that just acknowledges, see [`Self::errno`].
    pub fn is_error(&self) -> bool {
        self.message_type() == NLMSG_ERROR
    }

    pub(crate) fn is_done(&self) -> bool {
        self.message_type() == NLMSG_DONE
    }

    /// `sd_netlink_message_get_errno()`: what the kernel refused the request with. It may have explained that in the
    /// attribute [`NLMSGERR_ATTR_MSG`](crate::NLMSGERR_ATTR_MSG).
    pub fn errno(&self) -> Result {
        let error = i32::from_ne_bytes(self.get(NLMSG_HDRLEN));
        if self.is_error() && error < 0 {
            Err(Errno::from_raw(error.saturating_neg()))
        } else {
            Ok(())
        }
    }

    /// Where the attributes of an error message begin.
    fn error_attributes(&self) -> Option<usize> {
        if self.flags() & NLM_F_ACK_TLVS == 0 {
            return None;
        }
        // Behind the error is the request, complete unless this is said not to be the case.
        let request = u32_at(&self.data, NLMSG_HDRLEN + 4) as usize;
        let extra = if self.flags() & NLM_F_CAPPED != 0 {
            0
        } else {
            request.checked_sub(NLMSG_HDRLEN)?
        };
        NLMSGERR_SIZE.checked_add(extra)?.checked_add(NLMSG_HDRLEN)
    }

    /// Ends building the message, or leaves all containers, to read it from the beginning.
    pub fn rewind(&mut self, nl: &Netlink) -> Result {
        self.sealed = true;
        self.containers.truncate(1);
        if !self.containers[0].attributes.is_empty() {
            return Ok(());
        }
        let (policy_set, size) =
            netlink_get_policy_set_and_header_size(nl, self.message_type(), self.flags())?;
        let at = if self.is_error() {
            self.error_attributes()
        } else {
            Some(NLMSG_HDRLEN + size.next_multiple_of(ALIGNTO))
        };
        let attributes = at.map_or_else(BTreeMap::new, |at| {
            self.container_parse(at, self.data.len())
        });
        self.containers[0] = Container {
            policy_set,
            offset: 0,
            attributes,
        };
        Ok(())
    }
}
