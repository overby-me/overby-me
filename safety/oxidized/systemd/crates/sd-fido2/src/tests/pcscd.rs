//! A daemon for smart card readers, with the token made of software as the card. libpcsclite and ours talk to it.

use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use crate::tests::authenticator::Authenticator;
use crate::tests::card::Contactless;

const NO_SMARTCARD: u32 = 0x8010_000C;
const SHARING_VIOLATION: u32 = 0x8010_000B;
const INSUFFICIENT_BUFFER: u32 = 0x8010_0008;
const SERVICE_STOPPED: u32 = 0x8010_001E;
const UNKNOWN_READER: u32 = 0x8010_0009;
const REMOVED_CARD: u32 = 0x8010_0069;

/// What goes wrong
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trouble {
    None,
    /// The card has a protocol that nobody asked for.
    Protocol,
    /// Somebody else has the card for himself, now and then.
    Busy,
    /// After so many questions to the token there is no card anymore.
    Removed(usize),
    /// After so many the answers are cut to this size.
    Short(usize, usize),
    /// After so many the answers are larger than anybody wants.
    Long(usize),
}

pub struct State {
    /// The version of the protocol, 4.x
    pub minor: u32,
    /// Their names, `None` for a place where there is none
    pub readers: Vec<Option<String>>,
    /// The reader that has a card
    pub card_at: usize,
    pub card: Option<Contactless>,
    pub trouble: Trouble,
    commands: usize,
    pub open_cards: usize,
    pub violations: Vec<String>,
}

impl State {
    pub fn new(minor: u32, card: Option<Contactless>) -> Self {
        Self {
            minor,
            readers: vec![Some("Virtual Reader 00 00".into())],
            card_at: 0,
            card,
            trouble: Trouble::None,
            commands: 0,
            open_cards: 0,
            violations: Vec::new(),
        }
    }

    fn array(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for i in 0..16 {
            let name = self.readers.get(i).cloned().flatten().unwrap_or_default();
            let mut state = [0; 184];
            state[..name.len()].copy_from_slice(name.as_bytes());
            // Counter, state and so on are not looked at.
            state[128..].fill(if name.is_empty() { 0 } else { 0x55 });
            out.extend(state);
        }
        out
    }

    fn connect(&mut self, name: &[u8]) -> (u32, u32) {
        let name = name.split(|b| *b == 0).next().unwrap();
        let is_it = |r: &Option<String>| r.as_ref().is_some_and(|r| r.as_bytes() == name);
        let Some(at) = self.readers.iter().position(is_it) else {
            return (0, UNKNOWN_READER);
        };
        if at != self.card_at || self.card.is_none() {
            return (0, NO_SMARTCARD);
        }
        self.open_cards += 1;
        match self.trouble {
            Trouble::Protocol => (4, 0),
            // T=0 or T=1
            _ => (1 + self.minor % 2, 0),
        }
    }

    fn transmit(&mut self, command: &[u8]) -> (Vec<u8>, u32) {
        self.commands += 1;
        let n = self.commands;
        if self.trouble == Trouble::Busy && matches!(n % 20, 2 | 3) {
            return (vec![], SHARING_VIOLATION);
        }
        let card = self.card.as_mut().unwrap();
        // Not those about what it can do: libfido2 asks that more often. A message that comes in parts has to be complete.
        let questions = card.token.log.len();
        let is_part = command[0] & 0x10 != 0;
        let is_late = |after| questions >= after && !is_part;
        if matches!(self.trouble, Trouble::Removed(after) if is_late(after)) {
            return (vec![], REMOVED_CARD);
        }
        let mut answer = card.answer(command);
        match self.trouble {
            Trouble::Short(after, size) if is_late(after) => answer.truncate(size),
            Trouble::Long(after) if is_late(after) => answer.resize(265, 0x90),
            _ => {}
        }
        let status = if answer.len() > 264 {
            INSUFFICIENT_BUFFER
        } else {
            0
        };
        (answer, status)
    }
}

type Shared = Arc<Mutex<State>>;

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// All that is said to one client is also kept in `said`.
pub fn serve(state: &Mutex<State>, mut client: UnixStream, said: &mut Vec<u8>) {
    let mut is_known = false;
    let mut context = 0;
    let mut cards = Vec::new();
    loop {
        let mut header = [0; 8];
        if client.read_exact(&mut header).is_err() {
            lock(state).open_cards -= cards.len();
            return;
        }
        let word = |b: &[u8]| u32::from_ne_bytes(b.try_into().unwrap());
        let (size, command) = (word(&header[..4]) as usize, word(&header[4..]));
        let violation = |what: &str| {
            let what = format!("{what}: command {command:#x} with {size} bytes");
            lock(state).violations.push(what);
        };
        if size > 1000 {
            return violation("too large");
        }
        let mut body = vec![0; size];
        client.read_exact(&mut body).unwrap();
        let field = |i: usize| word(&body[4 * i..4 * i + 4]);
        let mut set = {
            let mut body = body.clone();
            move |i: usize, value: u32| {
                body[4 * i..4 * i + 4].copy_from_slice(&value.to_ne_bytes());
                body.clone()
            }
        };
        let expected = match command {
            0x01 | 0x06 | 0x11 => 12,
            0x02 => 8,
            0x04 => 152,
            0x09 => 32,
            _ => 0,
        };
        if size != expected || !is_known && command != 0x11 {
            return violation("wrong size, or nobody knows the version");
        }
        let minor = lock(state).minor;
        let answer = match command {
            0x11 => {
                let asked = field(1);
                is_known = field(0) == 4 && (4..=minor).contains(&asked);
                set(1, minor);
                set(2, if is_known { 0 } else { SERVICE_STOPPED })
            }
            0x01 if field(0) == 2 => {
                // libpcsclite asks again and again for one that it does not have yet.
                static NEXT: AtomicU32 = AtomicU32::new(0x4000_0000);
                context = NEXT.fetch_add(1, Ordering::Relaxed);
                set(1, context)
            }
            0x02 if field(0) == context && context != 0 => set(1, 0),
            0x16 if minor >= 6 => 16u32.to_ne_bytes().to_vec(),
            0x12 | 0x17 if (command == 0x17) == (minor >= 6) => lock(state).array(),
            0x04 if field(0) == context && (field(33), field(34)) == (2, 3) => {
                let (protocol, status) = lock(state).connect(&body[4..132]);
                let card = 0x1000 + cards.len() as u32;
                if status == 0 {
                    cards.push(card);
                }
                set(35, if status == 0 { card } else { 0 });
                set(36, protocol);
                set(37, status)
            }
            0x06 if cards.contains(&field(0)) && field(1) == 0 => {
                cards.retain(|c| *c != field(0));
                lock(state).open_cards -= 1;
                set(2, 0)
            }
            0x09 if cards.contains(&field(0)) && field(1) == 1 + minor % 2 && field(6) == 264 => {
                let mut command = vec![0; field(3) as usize];
                client.read_exact(&mut command).unwrap();
                let (data, status) = lock(state).transmit(&command);
                set(6, data.len() as u32);
                let mut answer = set(7, status);
                if status == 0 {
                    answer.extend(data);
                }
                answer
            }
            _ => return violation("this makes no sense"),
        };
        said.extend(&answer);
        if client.write_all(&answer).is_err() {
            lock(state).violations.push("nobody listens".into());
        }
    }
}

/// At the place that `$PCSCLITE_CSOCK_NAME` says
pub struct Pcscd(Shared);

impl Pcscd {
    /// There is one for this program, and nobody else may need it at the same time.
    pub fn new() -> &'static Self {
        static ONE: OnceLock<Pcscd> = OnceLock::new();
        ONE.get_or_init(|| {
            let path = std::env::temp_dir().join(format!("pcscd-{}.comm", std::process::id()));
            let _ = std::fs::remove_file(&path);
            let listener = UnixListener::bind(&path).unwrap();
            // SAFETY: the other tests that run now do not change the environment, and nobody has a pointer into it.
            unsafe { std::env::set_var("PCSCLITE_CSOCK_NAME", &path) };
            let state = Arc::new(Mutex::new(State::new(6, None)));
            let shared = state.clone();
            std::thread::spawn(move || {
                for client in listener.incoming() {
                    let state = shared.clone();
                    std::thread::spawn(move || serve(&state, client.unwrap(), &mut Vec::new()));
                }
            });
            Self(state)
        })
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.0)
    }

    /// Does something while this token is there.
    pub fn with_token<T>(&self, state: State, f: impl FnOnce() -> T) -> (Authenticator, T) {
        *self.state() = state;
        let r = f();
        // The last client says good-bye, and waits for the answer.
        let mut state = self.state();
        assert!(state.violations.is_empty(), "{:?}", state.violations);
        assert_eq!(state.open_cards, 0);
        (state.card.take().unwrap().token, r)
    }
}
