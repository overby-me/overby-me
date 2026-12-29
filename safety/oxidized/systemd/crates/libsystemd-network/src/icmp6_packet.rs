use std::cell::Cell;
use std::net::Ipv6Addr;
use std::os::fd::BorrowedFd;
use std::rc::Rc;

use sd_basic::socket_util::next_datagram_size_fd;
use sd_basic::time::{TripleTimestamp, Usec, clock_supported};
use sd_basic::{Errno, Result, log_debug_errno, log_debug_errno_field};

use crate::icmp6_util::icmp6_receive;

/// More is only possible with jumbograms, which could cause excessive processing.
const ICMP6_MAX_NORMAL_PAYLOAD_SIZE: usize = 65535;
/// `sizeof(struct icmp6_hdr)`: type, code, checksum, and four bytes that depend on the type.
pub const ICMP6_HEADER_SIZE: usize = 8;

/// A message as it came in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Icmp6Packet {
    pub ifindex: i32,
    sender_address: Cell<Ipv6Addr>,
    pub timestamp: TripleTimestamp,
    pub raw_packet: Vec<u8>,
}

impl Icmp6Packet {
    /// The null address stands for an unknown sender.
    pub fn new(
        ifindex: i32,
        sender_address: Ipv6Addr,
        timestamp: TripleTimestamp,
        raw_packet: Vec<u8>,
    ) -> Self {
        Self {
            ifindex,
            sender_address: Cell::new(sender_address),
            timestamp,
            raw_packet,
        }
    }

    pub fn set_sender_address(&self, addr: Option<Ipv6Addr>) {
        self.sender_address
            .set(addr.unwrap_or(Ipv6Addr::UNSPECIFIED));
    }

    pub fn get_sender_address(&self) -> Result<Ipv6Addr> {
        Some(self.sender_address.get())
            .filter(|a| !a.is_unspecified())
            .ok_or(Errno::ENODATA)
    }

    pub fn get_timestamp(&self, clock: libc::clockid_t) -> Result<Usec> {
        triple_timestamp_get(&self.timestamp, clock)
    }

    pub fn get_type(&self) -> Result<u8> {
        self.raw_packet
            .first()
            .copied()
            .filter(|_| self.raw_packet.len() >= ICMP6_HEADER_SIZE)
            .ok_or(Errno::EBADMSG)
    }

    fn verify(&self) -> Result {
        self.get_type()?;
        if self.raw_packet.get(1) != Some(&0) {
            return Err(Errno::EBADMSG);
        }
        if self.raw_packet.len() > ICMP6_MAX_NORMAL_PAYLOAD_SIZE {
            return Err(Errno::EMSGSIZE);
        }
        Ok(())
    }

    pub fn receive(fd: BorrowedFd<'_>) -> Result<Rc<Self>> {
        let mut raw_packet = vec![0; next_datagram_size_fd(fd)?];
        let (sender, ifindex, timestamp) =
            icmp6_receive(fd, &mut raw_packet).inspect_err(|r| match r {
                Errno::EADDRNOTAVAIL => {
                    log_debug_errno_field!(
                        r,
                        "ICMPv6: Received a packet from neither link-local nor null address."
                    );
                }
                Errno::EMULTIHOP => {
                    log_debug_errno_field!(
                        r,
                        "ICMPv6: Received a packet with an invalid hop limit."
                    );
                }
                Errno::EPFNOSUPPORT => {
                    log_debug_errno_field!(
                        r,
                        "ICMPv6: Received a packet with an invalid source address."
                    );
                }
                r => {
                    log_debug_errno!(r, "ICMPv6: Unexpected error while receiving a packet");
                }
            })?;
        let packet = Self::new(ifindex, sender, timestamp, raw_packet);
        packet.verify()?;
        Ok(Rc::new(packet))
    }
}

/// `EOPNOTSUPP` for clocks that such timestamps do not have, `ENODATA` if this one is not set.
pub(crate) fn triple_timestamp_get(
    timestamp: &TripleTimestamp,
    clock: libc::clockid_t,
) -> Result<Usec> {
    let has_clock = matches!(
        clock,
        libc::CLOCK_REALTIME
            | libc::CLOCK_REALTIME_ALARM
            | libc::CLOCK_MONOTONIC
            | libc::CLOCK_BOOTTIME
            | libc::CLOCK_BOOTTIME_ALARM
    );
    if !has_clock || !clock_supported(clock) {
        return Err(Errno::EOPNOTSUPP);
    }
    if !timestamp.is_set() {
        return Err(Errno::ENODATA);
    }
    Ok(timestamp.by_clock(clock))
}
