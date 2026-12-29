//! IPv4 and UDP headers for packet sockets.

use std::net::Ipv4Addr;

use sd_basic::log::LOG_DEBUG;
use sd_basic::{Errno, Result};

/// Every host has to be able to receive a datagram of this size, RFC 791.
pub const IPV4_MIN_REASSEMBLY_SIZE: usize = 576;

const IPHDR_SIZE: usize = 20;
const UDPHDR_SIZE: usize = 8;
/// Of both headers, if there are no IP options.
pub const IP_UDP_HEADER_SIZE: usize = IPHDR_SIZE + UDPHDR_SIZE;

/// The limit if the IP header has no options.
pub const UDP_PAYLOAD_MAX_SIZE: usize = u16::MAX as usize - IP_UDP_HEADER_SIZE;

const IPVERSION: u8 = 4;
const IPDEFTTL: u8 = 64;
const IPTOS_CLASS_CS6: u8 = 0xc0;
const IPPROTO_UDP: u8 = libc::IPPROTO_UDP as u8;

/// The sum in one's complement of what is given piece by piece, RFC 1071.
#[derive(Default)]
struct Checksum {
    sum: u64,
    /// The first half of a 16 bit word that is not complete yet.
    odd: Option<u8>,
}

impl Checksum {
    fn add_word(&mut self, high: u8, low: u8) {
        // Large enough for 2^48 words without a carry.
        self.sum += u64::from(u16::from_be_bytes([high, low]));
    }

    fn add(&mut self, mut buf: &[u8]) {
        if let (Some(high), [low, rest @ ..]) = (self.odd, buf) {
            self.add_word(high, *low);
            self.odd = None;
            buf = rest;
        }
        let (words, rest) = buf.as_chunks::<2>();
        for [high, low] in words {
            self.add_word(*high, *low);
        }
        if let [last] = rest {
            self.odd = Some(*last);
        }
    }

    fn finalize(mut self) -> u16 {
        if let Some(high) = self.odd {
            self.add_word(high, 0);
        }
        while self.sum >> 16 != 0 {
            self.sum = (self.sum & 0xffff) + (self.sum >> 16);
        }
        !(self.sum as u16)
    }
}

/// In the byte order of the host, unlike upstream.
pub fn ip_checksum(buf: &[u8]) -> u16 {
    let mut checksum = Checksum::default();
    checksum.add(buf);
    checksum.finalize()
}

fn udphdr_checksum(source: &[u8], destination: &[u8], udp: &[u8], payload: &[&[u8]]) -> u16 {
    let mut checksum = Checksum::default();
    checksum.add(source);
    checksum.add(destination);
    checksum.add(&[0, IPPROTO_UDP]);
    // The length, which is in the header as well.
    checksum.add(udp.get(4..6).unwrap_or_default());
    checksum.add(udp);
    for p in payload {
        checksum.add(p);
    }
    checksum.finalize()
}

/// The headers for a payload, which may be in pieces: first IPv4, then UDP. A negative `ip_service_type` is the default, CS6.
pub fn udp_packet_build(
    source_addr: Ipv4Addr,
    source_port: u16,
    destination_addr: Ipv4Addr,
    destination_port: u16,
    ip_service_type: i32,
    payload: &[&[u8]],
) -> Result<[u8; IP_UDP_HEADER_SIZE]> {
    let tos = match ip_service_type {
        ..0 => IPTOS_CLASS_CS6,
        t => u8::try_from(t).ok().ok_or(Errno::EINVAL)?,
    };
    let len: usize = payload.iter().map(|p| p.len()).sum();
    if len > UDP_PAYLOAD_MAX_SIZE {
        return Err(Errno::E2BIG);
    }

    let mut packet = [0; IP_UDP_HEADER_SIZE];
    let (ip, udp) = packet.split_at_mut(IPHDR_SIZE);
    ip[0] = IPVERSION << 4 | (IPHDR_SIZE / 4) as u8;
    ip[1] = tos;
    ip[2..4].copy_from_slice(&((IP_UDP_HEADER_SIZE + len) as u16).to_be_bytes());
    ip[8] = IPDEFTTL;
    ip[9] = IPPROTO_UDP;
    ip[12..16].copy_from_slice(&source_addr.octets());
    ip[16..20].copy_from_slice(&destination_addr.octets());
    let check = ip_checksum(ip);
    ip[10..12].copy_from_slice(&check.to_be_bytes());

    udp[0..2].copy_from_slice(&source_port.to_be_bytes());
    udp[2..4].copy_from_slice(&destination_port.to_be_bytes());
    udp[4..6].copy_from_slice(&((UDPHDR_SIZE + len) as u16).to_be_bytes());
    let check = udphdr_checksum(
        &source_addr.octets(),
        &destination_addr.octets(),
        udp,
        payload,
    );
    udp[6..8].copy_from_slice(&check.to_be_bytes());
    Ok(packet)
}

/// Checks the headers, and returns the payload. There may be garbage behind the packet.
pub fn udp_packet_verify(packet: &[u8], port: u16, checksum: bool) -> Result<&[u8]> {
    let be16 = |b: &[u8]| usize::from(u16::from_be_bytes([b[0], b[1]]));

    let Some(header) = packet.first_chunk::<IPHDR_SIZE>() else {
        return Err(sd_basic::log_full_synthetic!(
            LOG_DEBUG,
            Errno::EBADMSG,
            "IPv4: packet ({} bytes) smaller than minimum IP header ({IPHDR_SIZE} bytes), ignoring packet.",
            packet.len()
        ));
    };
    if header[0] >> 4 != IPVERSION {
        return Err(sd_basic::log_full_synthetic!(
            LOG_DEBUG,
            Errno::EBADMSG,
            "IPv4: packet is not IPv4, ignoring packet."
        ));
    }
    let iphdrlen = usize::from(header[0] & 0xf) * 4;
    if iphdrlen < IPHDR_SIZE {
        return Err(sd_basic::log_full_synthetic!(
            LOG_DEBUG,
            Errno::EBADMSG,
            "IPv4: IP header size ({iphdrlen} bytes) smaller than minimum ({IPHDR_SIZE} bytes), ignoring packet."
        ));
    }
    if packet.len() < iphdrlen {
        return Err(sd_basic::log_full_synthetic!(
            LOG_DEBUG,
            Errno::EBADMSG,
            "IPv4: packet ({} bytes) smaller than IP header size ({iphdrlen} bytes), ignoring packet.",
            packet.len()
        ));
    }
    let totlen = be16(&header[2..4]);
    if totlen < iphdrlen {
        return Err(sd_basic::log_full_synthetic!(
            LOG_DEBUG,
            Errno::EBADMSG,
            "IPv4: packet size ({totlen} bytes) by IP header is smaller than the IP header size ({iphdrlen}), ignoring packet."
        ));
    }
    if packet.len() < totlen {
        return Err(sd_basic::log_full_synthetic!(
            LOG_DEBUG,
            Errno::EBADMSG,
            "IPv4: packet ({} bytes) smaller than expected ({totlen}) by IP header, ignoring packet.",
            packet.len()
        ));
    }
    if header[9] != IPPROTO_UDP {
        return Err(sd_basic::log_full_synthetic!(
            LOG_DEBUG,
            Errno::EBADMSG,
            "IPv4: not UDP, ignoring packet."
        ));
    }
    let (ip, datagram) = packet[..totlen].split_at(iphdrlen);
    if ip_checksum(ip) != 0 {
        return Err(sd_basic::log_full_synthetic!(
            LOG_DEBUG,
            Errno::EBADMSG,
            "IPv4: invalid IP checksum, ignoring packet."
        ));
    }

    let Some((udp, payload)) = datagram.split_first_chunk::<UDPHDR_SIZE>() else {
        return Err(sd_basic::log_full_synthetic!(
            LOG_DEBUG,
            Errno::EBADMSG,
            "UDP: packet ({totlen} bytes) smaller than IP header + UDP header, ignoring packet."
        ));
    };
    let udplen = be16(&udp[4..6]);
    if udplen < UDPHDR_SIZE {
        return Err(sd_basic::log_full_synthetic!(
            LOG_DEBUG,
            Errno::EBADMSG,
            "UDP: UDP datagram ({udplen} bytes) smaller than UDP header ({UDPHDR_SIZE} bytes), ignoring packet."
        ));
    }
    if totlen != iphdrlen + udplen {
        return Err(sd_basic::log_full_synthetic!(
            LOG_DEBUG,
            Errno::EBADMSG,
            "UDP: packet length by IP header ({totlen} bytes) does not match with the one by UDP header \
             (IP header {iphdrlen} bytes + UDP {udplen} bytes = {} bytes), ignoring packet.",
            iphdrlen + udplen
        ));
    }
    let destination = be16(&udp[2..4]);
    if destination != usize::from(port) {
        return Err(sd_basic::log_full_synthetic!(
            LOG_DEBUG,
            Errno::EBADMSG,
            "UDP: to port {destination}, which is not the expected port ({port}), ignoring packet."
        ));
    }
    // Senders that leave the checksum out put 0 there.
    if checksum
        && udp[6..8] != [0, 0]
        && udphdr_checksum(&ip[12..16], &ip[16..20], udp, &[payload]) != 0
    {
        return Err(sd_basic::log_full_synthetic!(
            LOG_DEBUG,
            Errno::EBADMSG,
            "UDP: invalid UDP checksum, ignoring packet."
        ));
    }
    Ok(payload)
}
