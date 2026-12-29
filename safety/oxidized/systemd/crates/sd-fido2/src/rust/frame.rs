//! `src/io.c`: messages in reports of at most 64 bytes, CTAPHID

use sd_basic::log_debug;
use sd_basic::memory_util::Erased;

use super::Connection;
use crate::{Error, Result};

pub const REPORT_MAX: usize = 64;
const FIRST_HEADER: usize = 7;
const NEXT_HEADER: usize = 5;
pub const REPORT_MIN: usize = FIRST_HEADER + 1;

/// The channel to ask for one on
pub const BROADCAST: u32 = 0xffff_ffff;

pub const CMD_INIT: u8 = 0x06;
pub const CMD_CBOR: u8 = 0x10;
/// The last byte of the answer to [`CMD_INIT`]: whether CTAP2 is there, and not only its predecessor
const CAPABILITY_CBOR: u8 = 0x04;
const CMD_KEEPALIVE: u8 = 0x3b;
const FIRST: u8 = 0x80;

/// Something that reports go through, which is [`super::hid::Hid`] but for tests. Each function returns `None` for an error.
pub trait Transport {
    /// How long those that we get are, and those that we send, between [`REPORT_MIN`] and [`REPORT_MAX`]
    fn report_sizes(&self) -> (usize, usize) {
        (REPORT_MAX, REPORT_MAX)
    }

    /// Waits for one, and fills `report` with it.
    fn read(&mut self, report: &mut [u8]) -> Option<()>;

    /// `report` begins with its number, which is 0.
    fn write(&mut self, report: &[u8]) -> Option<()>;
}

/// The other end
pub struct Link {
    transport: Box<dyn Transport>,
    in_size: usize,
    out_size: usize,
    pub channel: u32,
}

impl Link {
    pub fn new(transport: Box<dyn Transport>) -> Result<Self> {
        let (in_size, out_size) = transport.report_sizes();
        let valid = REPORT_MIN..=REPORT_MAX;
        for (size, error) in [(in_size, Error::RX), (out_size, Error::TX)] {
            if !valid.contains(&size) {
                log_debug!("FIDO2: the device has reports of {size} bytes, refusing.");
                return Err(error);
            }
        }
        Ok(Self {
            transport,
            in_size,
            out_size,
            channel: BROADCAST,
        })
    }

    /// Asks for a channel of our own. Whether the token has CTAP2 comes with it.
    pub fn open(transport: Box<dyn Transport>) -> Result<(Self, bool)> {
        let mut nonce = [0; 8];
        getrandom::fill(&mut nonce).map_err(|_e| Error::INTERNAL)?;
        let mut link = Self::new(transport)?;
        link.send(CMD_INIT, &nonce)?;
        let answer = link.receive(CMD_INIT, 17)?;
        let Ok(
            [
                n @ ..,
                c0,
                c1,
                c2,
                c3,
                _version,
                _major,
                _minor,
                _build,
                capabilities,
            ],
        ) = <[u8; 17]>::try_from(&answer[..])
        else {
            return Err(Error::RX);
        };
        if n != nonce {
            log_debug!("FIDO2: got the answer for somebody else.");
            return Err(Error::RX);
        }
        link.channel = u32::from_ne_bytes([c0, c1, c2, c3]);
        Ok((link, capabilities & CAPABILITY_CBOR != 0))
    }

    fn send_report(&mut self, header: &[u8], data: &[u8]) -> Result {
        let mut report = Erased::from(vec![0; 1 + self.out_size]);
        let channel = self.channel.to_ne_bytes();
        let content = channel.iter().chain(header).chain(data);
        for (to, from) in report[1..].iter_mut().zip(content) {
            *to = *from;
        }
        self.transport.write(&report).ok_or(Error::TX)
    }

    pub fn send(&mut self, command: u8, data: &[u8]) -> Result {
        let size = u16::try_from(data.len()).map_err(|_too_large| Error::TX)?;
        let [high, low] = size.to_be_bytes();
        let (first, rest) = data
            .split_at_checked(self.out_size - FIRST_HEADER)
            .unwrap_or((data, &[]));
        self.send_report(&[FIRST | command, high, low], first)?;
        for (i, part) in rest.chunks(self.out_size - NEXT_HEADER).enumerate() {
            let number = u8::try_from(i)
                .ok()
                .filter(|n| n & FIRST == 0)
                .ok_or(Error::TX)?;
            self.send_report(&[number], part)?;
        }
        Ok(())
    }

    /// The channel of the next report, and what comes after that
    fn receive_report(&mut self) -> Result<(u32, Erased)> {
        let mut report = [0; REPORT_MAX];
        let report = &mut report[..self.in_size];
        self.transport.read(report).ok_or(Error::RX)?;
        let (channel, content) = report.split_first_chunk().ok_or(Error::RX)?;
        Ok((u32::from_ne_bytes(*channel), Erased::from(content.to_vec())))
    }

    /// The next message, which has to answer this command and be no longer than that.
    pub fn receive(&mut self, command: u8, max: usize) -> Result<Erased> {
        let first = loop {
            let (channel, content) = self.receive_report()?;
            if channel == self.channel && content[0] != FIRST | CMD_KEEPALIVE {
                break content;
            }
        };
        let size = usize::from(u16::from_be_bytes([first[1], first[2]]));
        if first[0] != FIRST | command || size > max {
            log_debug!(
                "FIDO2: got command {:#04x} with {size} bytes instead of {command:#04x}.",
                first[0]
            );
            return Err(Error::RX);
        }
        let mut message = Erased::from(vec![0; size]);
        let mut rest = &mut message[..];
        // Copies what belongs to the message. What comes after that in the last report is padding.
        let mut add = |part: &[u8]| {
            let n = part.len().min(rest.len());
            let (to, r) = std::mem::take(&mut rest).split_at_mut(n);
            to.copy_from_slice(&part[..n]);
            rest = r;
            !rest.is_empty()
        };
        let mut more = add(&first[3..]);
        let mut number = 0;
        while more {
            let (channel, content) = self.receive_report()?;
            if channel != self.channel || content[0] != number {
                log_debug!("FIDO2: got another report than number {number}.");
                return Err(Error::RX);
            }
            more = add(&content[1..]);
            number = number.checked_add(1).ok_or(Error::RX)?;
        }
        Ok(message)
    }
}

impl Connection for Link {
    fn send(&mut self, message: &[u8]) -> Result {
        self.send(CMD_CBOR, message)
    }

    fn receive(&mut self, max: usize) -> Result<Erased> {
        self.receive(CMD_CBOR, max)
    }
}
