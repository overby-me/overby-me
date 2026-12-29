//! `src/nfc.c`, `src/nfc_linux.c` and `src/netlink.c`: tokens at an NFC reader that the kernel has a driver for. CTAP 2.1, 11.3

use std::fs::File;
use std::io::{IoSliceMut, Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::rc::Rc;

use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::socket::{AddressFamily, SockFlag, SockType, socket};
use sd_basic::memory_util::Erased;
use sd_basic::time::{USEC_PER_MSEC, Usec, now, usec_sub_unsigned};
use sd_basic::{Errno, log_debug};
use sd_device::{Device, DeviceEnumerator};
use sd_netlink::netlink_types_genl::{
    NFC_ATTR_DEVICE_INDEX, NFC_ATTR_PROTOCOLS, NFC_ATTR_TARGET_INDEX, NFC_GENL_NAME,
};
use sd_netlink::{EventNetlink, Message, Netlink};

use super::Connection;
use crate::{DeviceInfo, Error, Result};

/// What libfido2 puts before the path in `/sys`
pub const PREFIX: &str = "nfc:/";

/// The application on the card
const FIDO: [u8; 8] = [0xa0, 0x00, 0x00, 0x06, 0x47, 0x2f, 0x00, 0x01];

/// How much of a message goes into one command
const PART_MAX: usize = 240;
/// In the class of a command: there is more to come.
const MORE: u8 = 0x10;
/// The class of commands for CTAP2
const CTAP2: u8 = 0x80;

const SELECT: u8 = 0xa4;
const MESSAGE: u8 = 0x10;
const GET_RESPONSE: u8 = 0xc0;

const NO_ERROR: [u8; 2] = [0x90, 0x00];
/// Of the two bytes at the end, the first one. The second one says how much more there is.
const MORE_DATA: u8 = 0x61;

/// A card that commands and answers of ISO 7816 go to and from, which is [`Target`] but for tests. Each function returns `None` for
/// an error.
pub trait Card {
    fn write(&mut self, command: &[u8]) -> Option<()>;

    /// Waits for an answer, and returns how long it is.
    fn read(&mut self, answer: &mut [u8]) -> Option<usize>;
}

/// The application on a card, once it is selected
pub struct Applet(Box<dyn Card>);

impl Applet {
    pub fn select(card: Box<dyn Card>) -> Result<Self> {
        let mut applet = Self(card);
        applet.command([0, SELECT, 4, 0], &FIDO, true)?;
        let mut answer = Vec::new();
        let status = applet.answer(0, &mut answer, 62)?;
        // Both of them have CTAP2, whatever the first one says.
        if status != NO_ERROR || !matches!(&answer[..], b"U2F_V2" | b"FIDO_2_0") {
            log_debug!("FIDO2: this card is no token.");
            return Err(Error::RX);
        }
        Ok(applet)
    }

    fn command(&mut self, header: [u8; 4], data: &[u8], is_last: bool) -> Result {
        let size = u8::try_from(data.len()).map_err(|_too_large| Error::TX)?;
        let command = Erased::from([&header[..], &[size], data, &[0]].concat());
        // How long the answer may be is only for the last one.
        let end = command.len() - usize::from(!is_last);
        self.0.write(&command[..end]).ok_or(Error::TX)
    }

    /// Adds the parts of an answer to `answer`, up to that size, and returns the status at the end.
    fn answer(&mut self, class: u8, answer: &mut Vec<u8>, max: usize) -> Result<[u8; 2]> {
        let mut part = Erased::from(vec![0; 256 + 2]);
        loop {
            let size = self.0.read(&mut part).ok_or(Error::RX)?;
            let (data, status) = part[..size].split_last_chunk().ok_or(Error::RX)?;
            if data.len() > max - answer.len() {
                log_debug!("FIDO2: this answer is too long.");
                return Err(Error::RX);
            }
            answer.extend(data);
            let [MORE_DATA, size] = *status else {
                return Ok(*status);
            };
            self.0
                .write(&[class, GET_RESPONSE, 0, 0, size])
                .ok_or(Error::RX)?;
        }
    }
}

impl Connection for Applet {
    fn send(&mut self, message: &[u8]) -> Result {
        let mut parts = message.chunks(PART_MAX).peekable();
        while let Some(part) = parts.next() {
            let is_last = parts.peek().is_none();
            let class = if is_last { CTAP2 } else { CTAP2 | MORE };
            self.command([class, MESSAGE, 0, 0], part, is_last)?;
            let mut status = [0; 2];
            if !is_last && (self.0.read(&mut status) != Some(2) || status != NO_ERROR) {
                log_debug!("FIDO2: the card does not take a message in parts.");
                return Err(Error::TX);
            }
        }
        Ok(())
    }

    fn receive(&mut self, max: usize) -> Result<Erased> {
        // With all of it reserved nothing is left behind in memory that was too small. The status needs room, too, for libfido2.
        let max = max - 2;
        let mut answer = Vec::with_capacity(max);
        let r = self.answer(CTAP2, &mut answer, max);
        let answer = Erased::from(answer);
        r.map(|_status| answer)
    }
}

const NFC_CMD_DEV_UP: u8 = 2;
const NFC_CMD_START_POLL: u8 = 6;
const NFC_CMD_GET_TARGET: u8 = 8;
const NFC_EVENT_TARGETS_FOUND: u8 = 9;
const NFC_PROTO_ISO14443: u32 = 4;

/// `struct sockaddr_nfc`
#[repr(C)]
struct SocketAddress {
    family: libc::sa_family_t,
    device: u32,
    target: u32,
    protocol: u32,
}

/// A card at a reader
pub struct Target(File);

impl Target {
    /// `None` if there is nothing at the reader right now.
    pub fn open(syspath: &str) -> Option<Self> {
        let device = Device::new_from_syspath(syspath)
            .and_then(|d| d.sysnum_unsigned())
            .inspect_err(|e| log_debug!("FIDO2: {syspath} is no NFC reader: {e}"))
            .ok()?;
        // The kernel stops to look for a card when the socket of whoever wants it is closed, but a bit later, and knows sockets by a
        // number. The first one of a process has the PID, and so would the next one after it. While there is this one others get
        // numbers that nobody had before, and what is left of an earlier one cannot stop us.
        let _first = Netlink::open_genl();
        let nl = Netlink::open_genl().map(EventNetlink::new);
        nl.and_then(|nl| Self::connect(device, find_target(&nl, device)?))
            .inspect_err(|e| log_debug!("FIDO2: there is no card at {syspath}: {e}"))
            .ok()
    }

    fn connect(device: u32, target: u32) -> sd_basic::Result<Self> {
        let address = SocketAddress {
            family: libc::AF_NFC as libc::sa_family_t,
            device,
            target,
            protocol: NFC_PROTO_ISO14443,
        };
        let flags = SockFlag::SOCK_CLOEXEC;
        let fd: OwnedFd = socket(AddressFamily::Nfc, SockType::SeqPacket, flags, None)?;
        // SAFETY: the address is one of this family, and the size is its size.
        let r = unsafe {
            libc::connect(
                fd.as_raw_fd(),
                (&raw const address).cast(),
                size_of_val(&address) as libc::socklen_t,
            )
        };
        nix::errno::Errno::result(r)?;
        Ok(Self(File::from(fd)))
    }
}

/// How long to wait for a card
const POLL_TIMEOUT: Usec = 100 * USEC_PER_MSEC;

/// The number of the card at a reader
fn find_target(nl: &EventNetlink<bool>, device: u32) -> sd_basic::Result<u32> {
    let request = |command| -> sd_basic::Result<Message> {
        let mut m = nl.genl_message_new(NFC_GENL_NAME, command)?;
        m.append_u32(NFC_ATTR_DEVICE_INDEX, device)?;
        Ok(m)
    };
    match nl.call(&mut request(NFC_CMD_DEV_UP)?, 0) {
        Err(Errno::EALREADY) => {}
        r => drop(r?),
    }
    // libfido2 does this after the next request, and could miss a card that is found at once.
    nl.genl_add_match(
        NFC_GENL_NAME,
        "events",
        NFC_EVENT_TARGETS_FOUND,
        Rc::new(move |found: &mut bool, m| {
            *found |= m.read_u32(NFC_ATTR_DEVICE_INDEX)? == device;
            Ok(true)
        }),
        "nfc-target",
    )?;
    let mut m = request(NFC_CMD_START_POLL)?;
    m.append_u32(NFC_ATTR_PROTOCOLS, 1 << NFC_PROTO_ISO14443)?;
    nl.call(&mut m, 0)?;

    let (mut found, start) = (false, now(libc::CLOCK_MONOTONIC));
    while !found {
        if nl.process(&mut found)? {
            continue;
        }
        let waited = usec_sub_unsigned(now(libc::CLOCK_MONOTONIC), start);
        if waited >= POLL_TIMEOUT {
            return Err(Errno::ETIMEDOUT);
        }
        nl.wait(POLL_TIMEOUT - waited)?;
    }
    let mut m = request(NFC_CMD_GET_TARGET)?;
    m.set_request_dump(true)?;
    let targets = nl.call_dump(&mut m, 0)?;
    let target = targets.first().ok_or(Errno::ENODEV)?;
    target.read_u32(NFC_ATTR_TARGET_INDEX)
}

impl Card for Target {
    fn write(&mut self, command: &[u8]) -> Option<()> {
        match (&self.0).write(command) {
            Ok(n) if n == command.len() => Some(()),
            r => {
                log_debug!("FIDO2: failed to write to the card: {r:?}");
                None
            }
        }
    }

    fn read(&mut self, answer: &mut [u8]) -> Option<usize> {
        let mut fds = [PollFd::new(self.0.as_fd(), PollFlags::POLLIN)];
        // The kernel puts a byte before it that is always 0.
        let mut header = [0xff];
        let r = poll(&mut fds, PollTimeout::NONE)
            .map_err(std::io::Error::from)
            .and_then(|_| {
                (&self.0)
                    .read_vectored(&mut [IoSliceMut::new(&mut header), IoSliceMut::new(answer)])
            });
        match r {
            Ok(n @ 1..) if header == [0] => Some(n - 1),
            r => {
                log_debug!("FIDO2: failed to read from the card: {r:?}");
                None
            }
        }
    }
}

fn device_info(d: &Device) -> Option<DeviceInfo> {
    let syspath = d.syspath();
    Applet::select(Box::new(Target::open(&syspath)?)).ok()?;
    let usb = d.parent_with_subsystem_devtype("usb", Some("usb_device"));
    let attribute = |a| usb.as_ref().ok()?.sysattr_value(a).ok();
    Some(DeviceInfo {
        path: format!("{PREFIX}{syspath}"),
        manufacturer: attribute("manufacturer").unwrap_or_default(),
        product: attribute("product").unwrap_or_default(),
    })
}

/// The tokens at the readers. This switches the readers on.
pub fn devices() -> impl Iterator<Item = DeviceInfo> {
    let mut e = DeviceEnumerator::new();
    e.add_match_subsystem("nfc", true);
    e.allow_uninitialized();
    if let Err(e) = e.scan_devices() {
        log_debug!("FIDO2: failed to look for NFC readers: {e}");
    }
    e.devices().into_iter().filter_map(|d| device_info(&d))
}
