//! A token made of software, with what systemd asks for, and with the mistakes that somebody could make on purpose

use std::collections::VecDeque;

use aes::Aes256;
use cbc::cipher::block_padding::NoPadding;
use cbc::cipher::{BlockModeDecrypt, BlockModeEncrypt, KeyIvInit};
use elliptic_curve::sec1::ToSec1Point;
use hkdf::Hkdf;
use hmac::{Hmac, KeyInit, Mac};
use p256::{PublicKey, SecretKey};
use sha2::{Digest, Sha256};

use crate::rust::frame::{BROADCAST, REPORT_MAX, Transport};
use crate::rust::{Item, Value};

/// xorshift64*
#[derive(Clone)]
pub struct Random(pub u64);

impl Random {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    pub fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    pub fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }

    pub fn pick<T: Clone>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())].clone()
    }

    /// Some of them, in the same order
    pub fn some<T: Clone>(&mut self, from: &[T]) -> Vec<T> {
        from.iter()
            .filter(|_| self.next() & 1 == 0)
            .cloned()
            .collect()
    }

    pub fn damage(&mut self, data: &mut Vec<u8>) {
        if data.is_empty() {
            data.push(0);
            return;
        }
        let i = self.below(data.len());
        match self.below(9) {
            // The same number, but longer than it has to be
            7 | 8 => {
                let small: Vec<_> = (0..data.len())
                    .filter(|i| matches!(data[*i], 0..=0x17 | 0x20..=0x37))
                    .collect();
                if !small.is_empty() {
                    let i = self.pick(&small);
                    let (major, n) = (data[i] & 0xe0, data[i] & 0x1f);
                    let long = [vec![major | 24, n], vec![major | 25, 0, n]];
                    data.splice(i..=i, self.pick(&long));
                }
            }
            0 => data.truncate(i),
            1 => drop(data.remove(i)),
            2 => data.insert(i, self.next() as u8),
            3 => {
                data[i] = self.pick(&[
                    0, 0x17, 0x18, 0x40, 0x5f, 0x7f, 0x80, 0x9f, 0xa0, 0xbf, 0xf5, 0xff,
                ])
            }
            4 => data[i] = data[i].wrapping_add(self.pick(&[1, 0x20, 0xe0, 0xff])),
            _ => data[i] ^= 1 << self.below(8),
        }
    }

    fn value(&mut self) -> Value {
        match self.below(9) {
            0 => Value::Int(self.pick(&[
                0,
                1,
                5,
                23,
                24,
                255,
                256,
                65536,
                i64::from(i32::MAX),
                1 << 31,
                1 << 32,
                i64::MAX,
            ])),
            1 => Value::Int(self.pick(&[
                -1,
                -7,
                -8,
                -24,
                -25,
                -257,
                -65535,
                -65536,
                -(1 << 31),
                -(1 << 40),
                i64::MIN,
            ])),
            2 => Value::Bytes(vec![]),
            3 => {
                let n = self.pick(&[1, 16, 32, 48, 64, 256]);
                Value::Bytes(self.bytes(n))
            }
            4 => Value::Text(
                self.pick(&["", "id", "hmac-secret", "type", "public-key\0", "ä"])
                    .to_owned(),
            ),
            5 => Value::Bool(self.next() & 1 == 0),
            6 => Value::Array(vec![]),
            7 => Value::Map(vec![]),
            _ => {
                let (a, b) = (self.value(), self.value());
                if self.one_in(2) {
                    Value::Array(vec![a, b])
                } else {
                    Value::Map(vec![(a, b)])
                }
            }
        }
    }

    /// Changes something in there, but leaves it well-formed.
    fn change(&mut self, v: &mut Value) {
        let deeper = !self.one_in(4);
        match v {
            Value::Array(a) if deeper && !a.is_empty() => {
                let i = self.below(a.len());
                match self.below(6) {
                    0 => drop(a.remove(i)),
                    1 => a.push(a[i].clone()),
                    _ => self.change(&mut a[i]),
                }
            }
            Value::Map(m) if deeper && !m.is_empty() => {
                let i = self.below(m.len());
                // The same name for C, and another one for CBOR
                let twin = match &m[i] {
                    (Value::Text(name), v) if self.one_in(4) => {
                        Some((Value::Text(format!("{name}\0")), v.clone()))
                    }
                    _ => None,
                };
                if let Some(twin) = twin {
                    m.insert(i + 1, twin);
                    return;
                }
                match self.below(8) {
                    0 => drop(m.remove(i)),
                    1 => m.insert(i, m[i].clone()),
                    2 => {
                        let j = self.below(m.len());
                        m.swap(i, j);
                    }
                    3 => m[i].0 = self.value(),
                    _ => self.change(&mut m[i].1),
                }
            }
            Value::Bytes(b) if deeper => self.damage(b),
            Value::Int(n) if deeper => *n = n.wrapping_add(self.pick(&[-1, 1, 2, 24, 1 << 16])),
            _ => *v = self.value(),
        }
    }
}

/// What it says about itself, and does
#[derive(Clone, Debug)]
pub struct Settings {
    pub seed: u64,
    pub ctap2: bool,
    pub options: Vec<(String, bool)>,
    pub extensions: Vec<String>,
    pub protocols: Vec<u8>,
    /// Whether it says more than anybody wants to know
    pub talkative: bool,
    pub pin: Option<String>,
    pub needs_pin: bool,
    pub retries: i64,
    pub id_size: usize,
    /// How many answers there are to one question
    pub assertions: i64,
}

impl Settings {
    pub fn random(r: &mut Random) -> Self {
        let mut options = r.some(&[
            "rk",
            "up",
            "uv",
            "plat",
            "alwaysUv",
            "clientPin",
            "credMgmt",
            "pinUvAuthToken",
        ]);
        if r.one_in(2) {
            options.extend(["clientPin", "pinUvAuthToken"]);
        }
        options.sort_by_key(|o| (o.len(), *o));
        options.dedup();
        Self {
            seed: r.next() | 1,
            ctap2: !r.one_in(20),
            options: options
                .into_iter()
                .map(|o| (o.to_owned(), !r.one_in(4)))
                .collect(),
            extensions: r
                .some(&["credProtect", "hmac-secret", "minPinLength"])
                .into_iter()
                .map(str::to_owned)
                .collect(),
            protocols: r.pick(&[
                vec![1],
                vec![2],
                vec![2, 1],
                vec![1, 2],
                vec![],
                vec![3],
                vec![1, 200],
            ]),
            talkative: r.one_in(3),
            pin: (!r.one_in(4)).then(|| "1234".to_owned()),
            needs_pin: r.one_in(3),
            retries: r.pick(&[0, 1, 8, 255, 256, 1 << 31]),
            id_size: r.pick(&[1, 16, 48, 64, 255, 256, 700]),
            assertions: r.pick(&[1, 1, 1, 1, 2, 3, 5]),
        }
    }

    /// How a good one is
    pub fn good(protocols: &[u8], modern: bool) -> Self {
        let options = [("up", true), ("clientPin", true), ("pinUvAuthToken", true)];
        Self {
            seed: 1,
            ctap2: true,
            options: options[..if modern { 3 } else { 2 }]
                .iter()
                .map(|(n, v)| ((*n).to_owned(), *v))
                .collect(),
            extensions: vec!["credProtect".into(), "hmac-secret".into()],
            protocols: protocols.to_vec(),
            talkative: true,
            pin: Some("1234".into()),
            needs_pin: false,
            retries: 8,
            id_size: 64,
            assertions: 1,
        }
    }
}

/// What is wrong with an answer
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// It says no, with this status
    Status(u8),
    /// Something in it is another thing.
    Change,
    /// Some bytes of it are others.
    Damage,
    /// Reports are missing, for others, too many, or in the wrong order.
    Frames,
}

type Keys = (u8, Vec<u8>);

pub struct Authenticator {
    s: Settings,
    pub random: Random,
    key: SecretKey,
    token: Vec<u8>,
    channel: u32,
    /// The part of a message that has come, how long it is to be, and the next report
    message: Vec<u8>,
    size: usize,
    sequence: u8,
    replies: VecDeque<Vec<u8>>,
    /// Which answer to have it in, counted without the ones to CTAPHID_INIT and authenticatorGetInfo
    pub fault: Option<(usize, Fault)>,
    /// Whether to have it in all answers to authenticatorGetInfo
    pub info_fault: Option<Fault>,
    answers: usize,
    /// While an answer is made that will be damaged: whether something may be changed in it before it is packed
    is_damaged: bool,
    /// and that nothing in it may be encrypted. Those bytes are others each time, and somebody could read them as something else.
    is_predictable: bool,
    /// The credential that there are more answers about
    question: Option<Vec<u8>>,
    /// What we were asked, with zeros in place of what is random
    pub log: Vec<Vec<u8>>,
    pub violations: Vec<String>,
    /// All answers to CBOR
    pub said: Vec<Vec<u8>>,
    /// Whether one of them says that there are more than 256 to come
    pub promises_many: bool,
}

fn text(s: &str) -> Value {
    Value::Text(s.to_owned())
}

fn status(n: u8) -> Vec<u8> {
    vec![n]
}

fn ok(answer: &Value) -> Vec<u8> {
    let mut out = vec![0];
    answer.encode(&mut out);
    out
}

/// The value of this number
fn parameter<'a>(m: &[(Item<'a>, Item<'a>)], n: u64) -> Option<Item<'a>> {
    m.iter()
        .find(|(k, _)| k.unsigned() == Some(n))
        .map(|(_, v)| *v)
}

fn mac(protocol: u8, key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(&key[..32]).unwrap();
    mac.update(data);
    mac.finalize().into_bytes()[..if protocol == 1 { 16 } else { 32 }].to_vec()
}

impl Authenticator {
    pub fn new(s: &Settings) -> Self {
        let mut random = Random(s.seed);
        let key = loop {
            if let Ok(key) = SecretKey::from_slice(&random.bytes(32)) {
                break key;
            }
        };
        Self {
            s: s.clone(),
            token: random.bytes(32),
            random,
            key,
            channel: 0x1234_5678,
            message: Vec::new(),
            size: 0,
            sequence: 0,
            replies: VecDeque::new(),
            fault: None,
            info_fault: None,
            answers: 0,
            is_damaged: false,
            is_predictable: false,
            question: None,
            log: Vec::new(),
            violations: Vec::new(),
            said: Vec::new(),
            promises_many: false,
        }
    }

    pub fn settings(&self) -> &Settings {
        &self.s
    }

    /// The HMAC that a credential gives for a salt
    pub fn secret(&self, credential: &[u8], salt: &[u8]) -> Vec<u8> {
        let key = Sha256::digest([&self.token[..], credential].concat());
        salt.chunks(32).flat_map(|s| mac(2, &key, s)).collect()
    }

    fn encrypt(&mut self, (protocol, keys): &Keys, data: &[u8]) -> Vec<u8> {
        let iv = if *protocol == 1 {
            vec![0; 16]
        } else {
            self.random.bytes(16)
        };
        if self.is_predictable {
            return self
                .random
                .bytes(if *protocol == 1 { 0 } else { 16 } + data.len());
        }
        let c = cbc::Encryptor::<Aes256>::new_from_slices(&keys[keys.len() - 32..], &iv).unwrap();
        let encrypted = c.encrypt_padded_vec::<NoPadding>(data);
        if *protocol == 1 {
            encrypted
        } else {
            [iv, encrypted].concat()
        }
    }

    fn decrypt((protocol, keys): &Keys, data: &[u8]) -> Vec<u8> {
        let (iv, data) = if *protocol == 1 {
            (&[0; 16][..], data)
        } else {
            data.split_at(16)
        };
        let c = cbc::Decryptor::<Aes256>::new_from_slices(&keys[keys.len() - 32..], iv).unwrap();
        c.decrypt_padded_vec::<NoPadding>(data).unwrap()
    }

    /// What follows from the key of the other side
    fn agree(&self, protocol: u8, x: &[u8], y: &[u8]) -> Keys {
        let peer = PublicKey::from_sec1_bytes(&[&[4], x, y].concat()).unwrap();
        let x = p256::ecdh::diffie_hellman(self.key.to_nonzero_scalar(), peer.as_affine());
        let x = x.raw_secret_bytes();
        if protocol == 1 {
            return (1, Sha256::digest(x).to_vec());
        }
        let mut keys = vec![0; 64];
        let kdf = Hkdf::<Sha256>::new(Some(&[0; 32]), x);
        kdf.expand(b"CTAP2 HMAC key", &mut keys[..32]).unwrap();
        kdf.expand(b"CTAP2 AES key", &mut keys[32..]).unwrap();
        (protocol, keys)
    }

    /// The same as a COSE key has it, and its coordinates
    fn agree_with<'a>(&mut self, protocol: u8, key: Item<'a>) -> (Keys, Vec<&'a [u8]>) {
        let entries = key.map().unwrap();
        let coordinate = |n| {
            entries
                .iter()
                .find(|(k, _)| k.negative() == Some(n))
                .unwrap()
                .1
                .bytes()
                .unwrap()
        };
        let (x, y) = (coordinate(1), coordinate(2));
        (self.agree(protocol, x, y), vec![x, y])
    }

    fn public_key(&self, algorithm: i64) -> Value {
        let point = self.key.public_key().to_sec1_point(false);
        let (x, y) = point.as_bytes()[1..].split_at(32);
        let (x, y) = (Value::from(x), Value::from(y));
        let int = Value::Int;
        Value::Map(match algorithm {
            -8 => vec![
                (int(1), int(1)),
                (int(3), int(-8)),
                (int(-1), int(6)),
                (int(-2), x),
            ],
            -257 => vec![
                (int(1), int(3)),
                (int(3), int(-257)),
                (int(-1), Value::Bytes(vec![0xab; 256])),
                (int(-2), Value::Bytes(vec![1, 0, 1])),
            ],
            _ => vec![
                (int(1), int(2)),
                (int(3), int(algorithm)),
                (int(-1), int(1)),
                (int(-2), x),
                (int(-3), y),
            ],
        })
    }

    fn info(&mut self) -> Value {
        let s = &self.s;
        let texts = |a: &[String]| Value::Array(a.iter().map(|e| text(e)).collect());
        let mut m = vec![
            (1, Value::Array(vec![text("U2F_V2"), text("FIDO_2_0")])),
            (2, texts(&s.extensions)),
            (3, Value::Bytes(vec![7; 16])),
            (
                4,
                Value::Map(
                    s.options
                        .iter()
                        .map(|(n, v)| (text(n), Value::Bool(*v)))
                        .collect(),
                ),
            ),
            (5, Value::Int(1200)),
            (
                6,
                Value::Array(s.protocols.iter().map(|p| i64::from(*p).into()).collect()),
            ),
        ];
        if s.talkative {
            let algorithm = Value::Map(vec![
                (text("alg"), Value::Int(-7)),
                (text("type"), text("public-key")),
            ]);
            m.extend([
                (7, Value::Int(8)),
                (8, Value::Int(128)),
                (9, Value::Array(vec![text("usb"), text("nfc")])),
                (10, Value::Array(vec![algorithm])),
                (11, Value::Int(2048)),
                (12, Value::Bool(false)),
                (13, Value::Int(4)),
                (14, Value::Int(328_966)),
                (15, Value::Int(32)),
                (16, Value::Int(0)),
                (17, Value::Int(3)),
                (18, Value::Int(2)),
                (19, Value::Map(vec![(text("FIPS-CMVP-2"), Value::Int(1))])),
                (20, Value::Int(25)),
                (21, Value::Array(vec![Value::Int(1)])),
                (22, Value::Array(vec![text("packed")])),
                (23, Value::Int(0)),
                (24, Value::Bool(true)),
                (25, Value::Bytes(vec![1; 32])),
                (26, Value::Array(vec![text("usb")])),
                (27, Value::Bool(true)),
                (28, Value::Bytes(vec![2; 32])),
                (29, Value::Int(63)),
                (30, Value::Bytes(vec![3; 32])),
                (31, Value::Array(vec![Value::Int(1), Value::Int(3)])),
            ]);
        }
        Value::Map(m.into_iter().map(|(k, v)| (Value::Int(k), v)).collect())
    }

    /// Changes a part of an answer that is packed into bytes later.
    fn maybe_change(&mut self, v: &mut Value) {
        if self.is_damaged && self.random.one_in(3) {
            let mut random = self.random.clone();
            random.change(v);
            self.random = random;
        }
    }

    fn make_credential(&mut self, m: &[(Item<'_>, Item<'_>)]) -> Vec<u8> {
        let hash = parameter(m, 1).unwrap().bytes().unwrap();
        match (
            parameter(m, 8).and_then(Item::bytes),
            parameter(m, 9).and_then(Item::unsigned),
        ) {
            (Some(proof), Some(protocol)) => {
                if proof != mac(protocol as u8, &self.token, hash) {
                    self.forget(&[proof], &[]);
                    return status(0x33);
                }
            }
            _ if self.s.needs_pin => return status(0x36),
            _ => {}
        }
        let algorithms = parameter(m, 4).unwrap().array().unwrap();
        let algorithm = algorithms[0].map().unwrap()[0].1.negative().unwrap();
        let algorithm = -1 - algorithm as i64;
        let extensions = parameter(m, 6)
            .map(|e| e.map().unwrap())
            .unwrap_or_default();

        let id = [vec![2], self.random.bytes(self.s.id_size - 1)].concat();
        let mut data = vec![9; 32];
        data.push(0x41 | if extensions.is_empty() { 0 } else { 0x80 });
        data.extend([0, 0, 0, 5]);
        data.extend([7; 16]);
        data.extend((id.len() as u16).to_be_bytes());
        data.extend(&id);
        let mut key = self.public_key(algorithm);
        self.maybe_change(&mut key);
        key.encode(&mut data);
        if !extensions.is_empty() {
            let mut out: Vec<_> = Vec::new();
            for (name, value) in extensions {
                let name = text(std::str::from_utf8(name.text().unwrap()).unwrap());
                let value = value
                    .unsigned()
                    .map_or(Value::Bool(true), |n| Value::Int(n as i64));
                out.push((name, value));
            }
            let mut out = Value::Map(out);
            self.maybe_change(&mut out);
            out.encode(&mut data);
        }
        let signature = self.random.bytes(70);
        let algorithm = self.random.pick(&[-7, -8, -35, -257, -65535]);
        let mut statement = vec![
            (text("alg"), Value::Int(algorithm)),
            (text("sig"), Value::Bytes(signature)),
        ];
        match self.random.below(3) {
            0 => statement.clear(),
            1 => statement.push((
                text("x5c"),
                Value::Array(vec![
                    Value::Bytes(vec![0x30; 600]),
                    Value::Bytes(vec![0x30]),
                ]),
            )),
            _ => {}
        }
        if self.random.one_in(5) {
            statement.extend([
                (text("pubArea"), Value::Bytes(vec![5; 80])),
                (text("certInfo"), Value::Bytes(vec![6; 80])),
            ]);
            statement.sort_by_key(|(k, _)| match k {
                Value::Text(t) => (t.len(), t.clone()),
                _ => unreachable!(),
            });
        }
        let format = self.random.pick(&["packed", "none", "fido-u2f", "tpm"]);
        ok(&Value::Map(vec![
            (Value::Int(1), text(format)),
            (Value::Int(2), Value::Bytes(data)),
            (Value::Int(3), Value::Map(statement)),
        ]))
    }

    fn get_assertion(&mut self, m: &[(Item<'_>, Item<'_>)]) -> Vec<u8> {
        let hash = parameter(m, 2).unwrap().bytes().unwrap();
        let list = parameter(m, 3).unwrap().array().unwrap();
        let id = list[0].map().unwrap()[0].1.bytes().unwrap().to_vec();
        let mut encrypted = None;
        if let Some(e) = parameter(m, 4) {
            let e = e.map().unwrap()[0].1.map().unwrap();
            let protocol = parameter(&e, 4).map_or(1, |p| p.unsigned().unwrap() as u8);
            let (keys, coordinates) = self.agree_with(protocol, parameter(&e, 1).unwrap());
            let salt = parameter(&e, 2).unwrap().bytes().unwrap();
            let proof = parameter(&e, 3).unwrap().bytes().unwrap();
            if proof != mac(protocol, &keys.1, salt) {
                return status(0x33);
            }
            let salt_clear = Self::decrypt(&keys, salt);
            self.forget(&[&coordinates[..], &[salt, proof]].concat(), &salt_clear);
            let secret = self.secret(&id, &salt_clear);
            encrypted = Some(self.encrypt(&keys, &secret));
        }
        let proof = parameter(m, 6).and_then(Item::bytes);
        if let (Some(proof), Some(protocol)) = (proof, parameter(m, 7).and_then(Item::unsigned))
            && proof != mac(protocol as u8, &self.token, hash)
        {
            // What it was made with is random.
            self.forget(&[proof], &[]);
            return status(0x33);
        }
        if id[0] % 2 == 1 {
            return status(0x2e);
        }
        if proof.is_none() && self.s.needs_pin {
            return status(0x36);
        }
        if self.s.assertions > 1 {
            self.question = Some(id.clone());
        }
        let count = self.s.assertions;
        self.assertion(&id, encrypted, count)
    }

    fn assertion(&mut self, id: &[u8], encrypted: Option<Vec<u8>>, count: i64) -> Vec<u8> {
        let mut data = vec![9; 32];
        data.push(1 | if encrypted.is_some() { 0x80 } else { 0 });
        data.extend([0, 0, 0, 6]);
        if let Some(e) = encrypted {
            let mut out = Value::Map(vec![(text("hmac-secret"), Value::Bytes(e))]);
            self.maybe_change(&mut out);
            out.encode(&mut data);
        }
        let credential = Value::Map(vec![
            (text("id"), Value::Bytes(id.to_vec())),
            (text("type"), text("public-key")),
        ]);
        let signature = self.random.bytes(70);
        let mut m = vec![
            (Value::Int(1), credential),
            (Value::Int(2), Value::Bytes(data)),
            (Value::Int(3), Value::Bytes(signature)),
        ];
        if self.random.one_in(3) {
            let user = vec![
                (text("id"), Value::Bytes(vec![1, 2, 3])),
                (text("icon"), text("https://example.com/icon.png")),
                (text("name"), text("somebody")),
                (text("displayName"), text("Some Body")),
            ];
            m.push((Value::Int(4), Value::Map(user)));
        }
        if count > 1 || self.random.one_in(4) {
            m.push((Value::Int(5), Value::Int(count)));
        }
        ok(&Value::Map(m))
    }

    fn client_pin(&mut self, m: &[(Item<'_>, Item<'_>)]) -> Vec<u8> {
        let protocol = parameter(m, 1).unwrap().unsigned().unwrap() as u8;
        let int = Value::Int;
        match parameter(m, 2).unwrap().unsigned().unwrap() {
            1 => ok(&Value::Map(vec![
                (int(3), int(self.s.retries)),
                (int(4), Value::Bool(false)),
            ])),
            2 => {
                let key = self.public_key(-25);
                ok(&Value::Map(vec![(int(1), key)]))
            }
            n @ (5 | 6 | 9) => {
                let (keys, mut random) = self.agree_with(protocol, parameter(m, 3).unwrap());
                let mut hash = Vec::new();
                if let Some(pin) = parameter(m, 6) {
                    random.push(pin.bytes().unwrap());
                    hash = Self::decrypt(&keys, pin.bytes().unwrap());
                }
                self.forget(&random, &hash);
                if n != 6 {
                    let Some(pin) = &self.s.pin else {
                        return status(0x35);
                    };
                    if hash != Sha256::digest(pin.as_bytes())[..16] {
                        return status(0x31);
                    }
                }
                let token = self.token.clone();
                let token = self.encrypt(&keys, &token);
                ok(&Value::Map(vec![(int(2), Value::Bytes(token))]))
            }
            _ => status(0x3e),
        }
    }

    /// Replaces what is random in the last question by zeros, and adds what it means.
    fn forget(&mut self, random: &[&[u8]], meaning: &[u8]) {
        let last = self.log.last_mut().unwrap();
        for r in random {
            let at = last.windows(r.len()).position(|w| w == *r).unwrap();
            last[at..at + r.len()].fill(0);
        }
        last.extend(meaning);
    }

    fn answer_cbor(&mut self, message: &[u8]) -> Vec<u8> {
        self.log.push(message.to_vec());
        let (command, rest) = message.split_first().unwrap();
        if rest.is_empty() {
            return match command {
                4 => ok(&self.info()),
                8 => {
                    let Some(id) = self.question.clone() else {
                        return status(0x30);
                    };
                    // Nobody looks at these, but they have to be whole.
                    let size = self.random.pick(&[
                        None,
                        None,
                        None,
                        Some(32),
                        Some(80),
                        Some(33),
                        Some(0),
                    ]);
                    let secret = size.map(|n| self.random.bytes(n));
                    self.assertion(&id, secret, 1)
                }
                _ => status(1),
            };
        }
        let (item, end) = Item::parse(rest).unwrap();
        if !end.is_empty() {
            self.violations
                .push("something after the parameters".into());
        }
        let m = item.map().unwrap();
        match command {
            1 => self.make_credential(&m),
            2 => self.get_assertion(&m),
            6 => self.client_pin(&m),
            _ => status(1),
        }
    }

    fn answer(&mut self, command: u8, message: &[u8]) {
        if command == 6 {
            if message.len() != 8 || self.channel != 0x1234_5678 {
                self.violations.push("CTAPHID_INIT".into());
            }
            let mut a = message.to_vec();
            a.extend(self.channel.to_ne_bytes());
            a.extend([2, 5, 4, 3, if self.s.ctap2 { 4 } else { 0 }]);
            self.reply(BROADCAST, command, &a, None);
            return;
        }
        let (a, fault) = self.answer_ctap2(message);
        let fault = fault.filter(|f| *f == Fault::Frames);
        self.reply(self.channel, command, &a, fault);
    }

    /// The answer, and what is wrong with it
    pub fn answer_ctap2(&mut self, message: &[u8]) -> (Vec<u8>, Option<Fault>) {
        let is_info = message == [4];
        let fault = if is_info {
            // These have to be the same each time.
            self.random = Random(self.s.seed ^ 77);
            self.info_fault
        } else {
            self.answers += 1;
            self.random = Random(self.s.seed.wrapping_add(self.answers as u64 * 1_234_567) | 1);
            self.fault
                .filter(|(n, _)| *n == self.answers)
                .map(|(_, f)| f)
        };
        self.is_damaged = matches!(fault, Some(Fault::Change | Fault::Damage));
        self.is_predictable = self.is_damaged || fault == Some(Fault::Frames);
        let mut a = self.answer_cbor(message);
        if is_info {
            self.log.pop();
        }
        match fault {
            Some(Fault::Status(n)) => a = status(n),
            Some(Fault::Change) if a.len() > 1 => {
                let mut v = decode(Item::parse(&a[1..]).unwrap().0);
                self.random.change(&mut v);
                a = ok(&v);
            }
            Some(Fault::Damage) => {
                for _ in 0..=self.random.below(3) {
                    self.random.damage(&mut a);
                }
            }
            _ => {}
        }
        if message[0] == 2
            && let Some((answer, _)) = a.get(1..).and_then(Item::parse)
        {
            let count = answer.map().and_then(|m| parameter(&m, 5)?.unsigned());
            self.promises_many |= count > Some(256);
        }
        self.said.push(a.clone());
        (a, fault)
    }

    fn reply(&mut self, channel: u32, command: u8, message: &[u8], fault: Option<Fault>) {
        let report = |channel: u32, content: &[u8]| {
            let mut r = [&channel.to_ne_bytes()[..], content].concat();
            r.resize(REPORT_MAX, 0);
            r
        };
        let size = (message.len() as u16).to_be_bytes();
        let (first, rest) = message.split_at(message.len().min(57));
        let mut reports = vec![report(
            channel,
            &[&[0x80 | command, size[0], size[1]], first].concat(),
        )];
        reports.extend(
            rest.chunks(59)
                .enumerate()
                .map(|(i, c)| report(channel, &[&[i as u8], c].concat())),
        );
        // While it waits for the user
        let keepalive = report(channel, &[0xbb, 0, 1, 2]);
        if self.random.one_in(4) {
            reports.insert(0, keepalive.clone());
        }
        if fault.is_some() {
            let i = self.random.below(reports.len());
            match self.random.below(8) {
                0 => reports.truncate(i),
                1 => drop(reports.remove(i)),
                2 => reports.insert(i, report(0x8765_4321, &[0x90, 0, 1, 0])),
                3 => reports.insert(i, keepalive),
                4 => reports.insert(i, report(channel, &[0xbf, 0, 1, 6])),
                5 => reports.insert(i, reports[i].clone()),
                6 => {
                    let n = self.random.below(16);
                    reports[i][n] ^= 1 << self.random.below(8);
                }
                _ => reports[i][5] = 0xff,
            }
        }
        self.replies.extend(reports);
    }
}

/// The same as something to be sent
pub fn decode(i: Item<'_>) -> Value {
    if let Some(n) = i.unsigned() {
        Value::Int(n as i64)
    } else if let Some(n) = i.negative() {
        Value::Int(-1 - n as i64)
    } else if let Some(b) = i.bytes() {
        Value::Bytes(b.to_vec())
    } else if let Some(t) = i.text() {
        Value::Text(String::from_utf8(t.to_vec()).unwrap())
    } else if let Some(b) = i.bool() {
        Value::Bool(b)
    } else if let Some(a) = i.array() {
        Value::Array(a.into_iter().map(decode).collect())
    } else {
        Value::Map(
            i.map()
                .unwrap()
                .into_iter()
                .map(|(k, v)| (decode(k), decode(v)))
                .collect(),
        )
    }
}

impl Transport for Authenticator {
    fn read(&mut self, report: &mut [u8]) -> Option<()> {
        report.copy_from_slice(&self.replies.pop_front()?);
        Some(())
    }

    fn write(&mut self, report: &[u8]) -> Option<()> {
        // What nobody has read is lost, as in a real one.
        self.replies.clear();
        let (number, report) = report.split_first()?;
        let (channel, content) = report.split_first_chunk()?;
        let expected = if self.size == 0 && self.message.is_empty() && content[0] == 0x86 {
            BROADCAST
        } else {
            self.channel
        };
        if *number != 0 || report.len() != REPORT_MAX || u32::from_ne_bytes(*channel) != expected {
            self.violations.push(format!(
                "report {number} with {} bytes for {channel:?}",
                report.len()
            ));
        }
        let is_first = content[0] & 0x80 != 0;
        let part = if is_first {
            self.size = u16::from_be_bytes([content[1], content[2]]).into();
            self.message = vec![content[0]];
            self.sequence = 0;
            &content[3..]
        } else {
            if content[0] != self.sequence {
                self.violations.push(format!(
                    "report {} instead of {}",
                    content[0], self.sequence
                ));
            }
            self.sequence += 1;
            &content[1..]
        };
        let missing = 1 + self.size - self.message.len();
        let (part, padding) = part.split_at(missing.min(part.len()));
        if padding.iter().any(|b| *b != 0) {
            self.violations.push("something after the message".into());
        }
        self.message.extend(part);
        if self.message.len() == 1 + self.size {
            let message = std::mem::take(&mut self.message);
            self.size = 0;
            self.answer(message[0] & 0x7f, &message[1..]);
        }
        Some(())
    }
}
