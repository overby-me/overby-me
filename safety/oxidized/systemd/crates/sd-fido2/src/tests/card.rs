//! The token made of software as a card

use std::collections::VecDeque;

use crate::rust::nfc::Card;
use crate::tests::authenticator::{Authenticator, Fault};

const FIDO: [u8; 8] = [0xa0, 0, 0, 6, 0x47, 0x2f, 0, 1];

pub struct Contactless {
    pub token: Authenticator,
    /// The parts of a message that have come
    message: Vec<u8>,
    /// What is left of an answer, or what comes in place of the next parts
    rest: Vec<u8>,
    broken: Option<VecDeque<Vec<u8>>>,
    /// How much of an answer there is in one part
    part: usize,
    is_selected: bool,
}

impl Contactless {
    pub fn new(token: Authenticator, part: usize) -> Self {
        assert!((1..=256).contains(&part));
        Self {
            token,
            message: Vec::new(),
            rest: Vec::new(),
            broken: None,
            part,
            is_selected: false,
        }
    }

    fn violation(&mut self, what: &str, command: &[u8]) -> Vec<u8> {
        self.token
            .violations
            .push(format!("{what}: {command:02x?}"));
        vec![0x6d, 0]
    }

    fn next_part(&mut self) -> Vec<u8> {
        if let Some(broken) = &mut self.broken {
            return broken.pop_front().unwrap_or_else(|| vec![0x6f, 0]);
        }
        let rest = self.rest.split_off(self.rest.len().min(self.part));
        let part = std::mem::replace(&mut self.rest, rest);
        let status = match self.rest.len() {
            0 => [0x90, 0],
            n => [0x61, n.try_into().unwrap_or(0)],
        };
        [part, status.to_vec()].concat()
    }

    /// The parts of an answer, with a mistake in them
    fn break_parts(&mut self) {
        let mut parts = Vec::new();
        loop {
            let part = self.next_part();
            let is_last = part[part.len() - 2] != 0x61;
            parts.push(part);
            if is_last {
                break;
            }
        }
        let random = &mut self.token.random;
        let i = random.below(parts.len());
        let end = parts[i].len();
        match random.below(7) {
            0 => parts.truncate(i),
            1 => drop(parts.remove(i)),
            2 => parts.insert(i, parts[i].clone()),
            3 => parts[i].truncate(random.below(3)),
            4 => parts[i][end - 1] = random.next() as u8,
            5 => parts[i][end - 2] = random.pick(&[0x61, 0x90, 0x6a, 0]),
            _ => {
                let more = random.below(259 - end);
                let more = random.bytes(more);
                parts[i].splice(0..0, more);
            }
        }
        self.broken = Some(parts.into());
    }

    pub fn answer(&mut self, command: &[u8]) -> Vec<u8> {
        let Some(([class, instruction, p1, p2, size], data)) = command.split_first_chunk() else {
            return self.violation("this is no command", command);
        };
        let size = usize::from(*size);
        match (class, instruction, p1, p2) {
            (0, 0xa4, 4, 0) if size == data.len() - 1 && data[..size] == FIDO => {
                self.is_selected = true;
                let version = if self.token.random.one_in(2) {
                    &b"FIDO_2_0"[..]
                } else {
                    b"U2F_V2"
                };
                [version, &[0x90, 0]].concat()
            }
            _ if !self.is_selected => self.violation("nothing is selected", command),
            (0x90, 0x10, 0, 0) if size == data.len() && size == 240 => {
                self.message.extend(data);
                vec![0x90, 0]
            }
            (0x80, 0x10, 0, 0) if size + 1 == data.len() && data[size] == 0 && size <= 240 => {
                self.message.extend(&data[..size]);
                let message = std::mem::take(&mut self.message);
                let (answer, fault) = self.token.answer_ctap2(&message);
                self.rest = answer;
                self.broken = None;
                if fault == Some(Fault::Frames) {
                    self.break_parts();
                }
                self.next_part()
            }
            (0x80, 0xc0, 0, 0) if data.is_empty() => self.next_part(),
            _ => self.violation("unknown command", command),
        }
    }
}

/// A card that is asked without the kernel in between
pub struct Direct(pub Contactless, pub Option<Vec<u8>>);

impl Card for Direct {
    fn write(&mut self, command: &[u8]) -> Option<()> {
        self.1 = Some(self.0.answer(command));
        Some(())
    }

    fn read(&mut self, answer: &mut [u8]) -> Option<usize> {
        let a = self.1.take()?;
        let n = a.len().min(answer.len());
        answer[..n].copy_from_slice(&a[..n]);
        Some(n)
    }
}
