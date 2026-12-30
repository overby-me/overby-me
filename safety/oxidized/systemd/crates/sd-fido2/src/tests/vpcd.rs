//! The token made of software in the virtual reader of vsmartcard, whose driver in pcscd listens on a port of this machine.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::tests::authenticator::Authenticator;
use crate::tests::card::Contactless;

const PORT: u16 = 0x8c7b;
/// Of a card that has the protocol T=1 and says nothing else
const ANSWER_TO_RESET: [u8; 5] = [0x3b, 0x80, 0x80, 0x01, 0x01];

type Slot = Arc<Mutex<Option<Contactless>>>;

pub struct VirtualCard(Slot);

impl VirtualCard {
    /// It stays in the reader as long as this program runs.
    pub fn insert() -> Self {
        // pcscd may start only when somebody asks for it.
        let _ = crate::rust::devices();
        let connect = |_| {
            std::thread::sleep(Duration::from_millis(100));
            TcpStream::connect(("127.0.0.1", PORT)).ok()
        };
        let mut driver = (0..50)
            .find_map(connect)
            .expect("this needs pcscd with the driver vpcd, in a VM");
        let slot = Slot::default();
        let shared = slot.clone();
        std::thread::spawn(move || {
            let mut size = [0; 2];
            while driver.read_exact(&mut size).is_ok() {
                let mut message = vec![0; u16::from_be_bytes(size).into()];
                driver.read_exact(&mut message).unwrap();
                let mut answer = match message[..] {
                    // Power off, power on, reset
                    [0..=2] => continue,
                    [4] => ANSWER_TO_RESET.to_vec(),
                    _ => {
                        let mut slot = shared.lock().unwrap_or_else(PoisonError::into_inner);
                        slot.as_mut().map_or(vec![0x6f, 0], |c| c.answer(&message))
                    }
                };
                // The driver would wait for more than nothing, and pcscd with it. This is as wrong.
                if answer.is_empty() {
                    answer.push(0x6f);
                }
                let size = (answer.len() as u16).to_be_bytes();
                driver.write_all(&[&size[..], &answer].concat()).unwrap();
            }
        });
        Self(slot)
    }

    /// Does something while the card is this token.
    pub fn with_token<T>(
        &self,
        a: Authenticator,
        part: usize,
        f: impl FnOnce() -> T,
    ) -> (Authenticator, T) {
        let slot = || self.0.lock().unwrap_or_else(PoisonError::into_inner);
        *slot() = Some(Contactless::new(a, part));
        let r = f();
        let card = slot().take().unwrap();
        (card.token, r)
    }
}
