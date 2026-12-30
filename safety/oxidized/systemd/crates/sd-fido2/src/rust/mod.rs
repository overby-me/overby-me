//! Without libfido2, for tokens at the USB port, at NFC readers and at those for smart cards.
//!
//! [`hid`] finds the devices and passes reports to them and back, [`frame`] makes messages of the reports, [`nfc`] does all this for
//! readers of the kernel and [`pcsc`] for those of pcscd, [`cbor`] is what is in the messages, [`pin`] what both sides agree on so that nobody at the bus reads a PIN or a secret, and [`Device`] has the commands.
//!
//! It never takes more memory than for one message. A token can keep us waiting for as long as it wants, as with libfido2.

mod cbor;
mod device;
pub mod frame;
mod hid;
pub mod nfc;
pub mod pcsc;
mod pin;

pub use device::Device;

use sd_basic::memory_util::Erased;

use crate::{DeviceInfo, Result};

/// How many devices are listed at most, as many as systemd asks libfido2 for
const DEVICES_MAX: usize = 64;

/// What messages of CTAP2 go through
pub trait Connection {
    fn send(&mut self, message: &[u8]) -> Result;

    /// The answer, which may have at most `max` bytes. There is no limit to how long that can take, since the user may have to find
    /// the token first.
    fn receive(&mut self, max: usize) -> Result<Erased>;
}

/// There is nothing to load.
pub fn dlopen_libfido2(_log_level: i32) -> sd_basic::Result {
    Ok(())
}

/// The tokens that are there. That includes those with the predecessor of FIDO2 only.
pub fn devices() -> Result<Vec<DeviceInfo>> {
    Ok(hid::devices()
        .chain(nfc::devices())
        .chain(pcsc::devices())
        .take(DEVICES_MAX)
        .collect())
}

#[cfg(test)]
pub use cbor::{Item, Value};
#[cfg(test)]
pub use pin::{Coordinates, Protocol, SharedSecret};
