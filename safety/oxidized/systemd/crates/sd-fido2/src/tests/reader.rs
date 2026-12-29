//! An NFC reader for the kernel, with the token made of software in front of it: `/dev/virtual_nci` is the other end of a driver, where a
//! chip speaks the NFC Controller Interface.

use std::fs::File;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::tests::authenticator::Authenticator;
use crate::tests::card::Contactless;

const COMMAND: u8 = 0x20;
const RESPONSE: u8 = 0x40;
const NOTIFICATION: u8 = 0x60;
/// Of a message for or from the card: there is more to come.
const MORE: u8 = 0x10;

type Slot = Arc<Mutex<Option<Contactless>>>;

pub struct Reader {
    pub syspath: String,
    slot: Slot,
}

impl Reader {
    /// It is there as long as this program.
    pub fn new() -> Self {
        let device = File::options()
            .read(true)
            .write(true)
            .open("/dev/virtual_nci")
            .expect("this needs root in a VM, and the module virtual_ncidev");
        // No other machine has two.
        let names = std::fs::read_dir("/sys/devices/virtual/nfc").unwrap();
        let name = names.last().unwrap().unwrap().path();
        let slot = Slot::default();
        let chip = Chip {
            device,
            slot: slot.clone(),
            is_active: false,
            command: Vec::new(),
        };
        std::thread::spawn(move || {
            // Without it the kernel would wait for half a minute each time.
            let run = std::panic::AssertUnwindSafe(|| chip.run());
            if std::panic::catch_unwind(run).is_err() {
                std::process::abort();
            }
        });
        Self {
            syspath: name.to_str().unwrap().to_owned(),
            slot,
        }
    }

    /// Does something while this token is there.
    pub fn with_token<T>(
        &self,
        a: Authenticator,
        part: usize,
        f: impl FnOnce() -> T,
    ) -> (Authenticator, T) {
        let slot = || self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        *slot() = Some(Contactless::new(a, part));
        let r = f();
        // Until the kernel has noticed that nobody is looking anymore: libfido2 always has the same number, see `Target::open()`.
        std::thread::sleep(Duration::from_millis(5));
        let card = slot().take().unwrap();
        (card.token, r)
    }
}

struct Chip {
    device: File,
    slot: Slot,
    is_active: bool,
    /// The parts that have come
    command: Vec<u8>,
}

impl Chip {
    fn send(&mut self, kind: u8, number: u8, content: &[u8]) {
        let size = content.len().try_into().unwrap();
        let packet = [&[kind, number, size], content].concat();
        self.device.write_all(&packet).unwrap();
    }

    fn run(mut self) {
        let mut packet = [0; 3 + 255];
        loop {
            let n = self.device.read(&mut packet).unwrap();
            let (header, content) = packet[..n].split_at(3);
            if header[0] & 0xe0 == 0 {
                self.command.extend(content);
                if header[0] & MORE == 0 {
                    self.exchange();
                }
            } else if header[0] & 0xe0 == COMMAND {
                self.control(header[0] & 0x0f, header[1], content);
            }
        }
    }

    fn exchange(&mut self) {
        let command = std::mem::take(&mut self.command);
        let answer = self
            .slot
            .lock()
            .unwrap()
            .as_mut()
            .map(|card| card.answer(&command));
        let Some(answer) = answer else { return };
        let (first, last) = answer.split_at(answer.len().saturating_sub(1) / 255 * 255);
        for part in first.chunks(255) {
            self.send(MORE, 0, part);
        }
        self.send(0, 0, last);
    }

    fn control(&mut self, group: u8, number: u8, content: &[u8]) {
        let response = match (group, number) {
            // CORE_RESET: version 1.0, and the configuration is the one from the beginning
            (0, 0) => vec![0, 0x10, 1],
            // CORE_INIT: no features, the interfaces "frame" and ISO-DEP, one connection, sizes, and as much credit as anybody wants
            (0, 1) => vec![
                0, 0, 0, 0, 0, 2, 1, 2, 1, 0, 0, 255, 0, 0, 255, 255, 0, 0, 0, 0, 0,
            ],
            // CORE_SET_CONFIG
            (0, 2) => vec![0, 0],
            _ => vec![0],
        };
        self.send(RESPONSE | group, number, &response);
        match (group, number) {
            // RF_DISCOVER
            (1, 3) if self.slot.lock().unwrap().is_some() => {
                // libfido2 begins to listen after the kernel has begun to look.
                std::thread::sleep(Duration::from_millis(20));
                // RF_INTF_ACTIVATED: ISO-DEP by means of NFC-A, whose parameters are SENS_RES, a number of 4 bytes, and SEL_RES
                let technology = [0x44, 0, 4, 1, 2, 3, 4, 1, 0x20];
                // and after the bit rates the answer to RATS
                let answer_to_select = [6, 0x78, 0x80, 0x70, 2, 0, 0];
                let content = [
                    &[1, 2, 4, 0, 255, 255, technology.len() as u8],
                    &technology[..],
                    &[0, 0, 0, answer_to_select.len() as u8],
                    &answer_to_select,
                ]
                .concat();
                self.is_active = true;
                self.send(NOTIFICATION | 1, 5, &content);
            }
            // RF_DEACTIVATE
            (1, 6) if self.is_active => {
                self.is_active = false;
                self.command.clear();
                self.send(NOTIFICATION | 1, 6, &[content[0], 0]);
            }
            _ => {}
        }
    }
}
