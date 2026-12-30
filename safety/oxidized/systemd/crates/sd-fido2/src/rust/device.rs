//! `src/dev.c`, `src/info.c`, `src/cred.c`, `src/assert.c` and `src/pin.c`: the commands of a token, CTAP 2.1, 6

use sd_basic::log_debug;
use sd_basic::memory_util::Erased;

use super::Connection;
use super::cbor::{Item, Value};
use super::frame::{Link, Transport};
use super::hid::Hid;
use super::nfc::{self, Applet, Card};
use super::pcsc;
use super::pin::{Coordinates, Protocol, SharedSecret, authenticate, hash_pin};
use crate::{Algorithm, Assertion, Credential, Error, Info, Result};

const MESSAGE_MAX: usize = 2048;
/// The answer to `authenticatorMakeCredential` can have certificates in it.
const MESSAGE_MAX_CREDENTIAL: usize = 4096;

const MAKE_CREDENTIAL: u8 = 0x01;
const GET_ASSERTION: u8 = 0x02;
const GET_INFO: u8 = 0x04;
const CLIENT_PIN: u8 = 0x06;
const GET_NEXT_ASSERTION: u8 = 0x08;

/// Subcommands of `authenticatorClientPIN`
const GET_PIN_RETRIES: i64 = 1;
const GET_KEY_AGREEMENT: i64 = 2;
const GET_PIN_TOKEN: i64 = 5;
const GET_TOKEN_USING_UV: i64 = 6;
const GET_TOKEN_USING_PIN: i64 = 9;

/// What the token that we ask for is good for
const PERMISSION_MAKE_CREDENTIAL: i64 = 1;
const PERMISSION_GET_ASSERTION: i64 = 2;

/// How many answers there may be to one question. libfido2 takes any number, and reserves memory for all.
const ASSERTIONS_MAX: u64 = 256;

/// Of authenticator data
const FLAG_CREDENTIAL: u8 = 0x40;
const FLAG_EXTENSIONS: u8 = 0x80;

/// The part of a message is not what it should be.
struct Malformed;

type Parsed<T = ()> = std::result::Result<T, Malformed>;

/// An `Option` in the place of an error
trait OrMalformed<T> {
    fn required(self) -> Parsed<T>;
}

impl<T> OrMalformed<T> for Option<T> {
    fn required(self) -> Parsed<T> {
        self.ok_or(Malformed)
    }
}

/// Puts it where nothing may be yet. That there are two of a name is only possible with a NUL in one, see [`Item::text`].
fn set_once<T>(to: &mut Option<T>, value: T) -> Parsed {
    if to.replace(value).is_some() {
        Err(Malformed)
    } else {
        Ok(())
    }
}

/// The entries that have a number of one byte. Others are not for us.
fn numbered(m: Item<'_>) -> Parsed<Vec<(u64, Item<'_>)>> {
    let entries = m.map().required()?;
    Ok(entries
        .into_iter()
        .filter_map(|(k, v)| Some((k.key()?, v)))
        .collect())
}

/// The same with names
fn named(m: Item<'_>) -> Parsed<Vec<(&[u8], Item<'_>)>> {
    let entries = m.map().required()?;
    Ok(entries
        .into_iter()
        .filter_map(|(k, v)| Some((k.text()?, v)))
        .collect())
}

fn to_string(text: &[u8]) -> String {
    String::from_utf8_lossy(text).into_owned()
}

/// The same, with what only this module needs
struct Details {
    info: Info,
    /// PIN/UV auth protocols
    protocols: Vec<u8>,
}

impl Details {
    fn parse(answer: Item<'_>) -> Parsed<Self> {
        let mut info = Info::default();
        let mut protocols = Vec::new();
        let strings = |v: Item<'_>| -> Parsed<Vec<String>> {
            let items = v.array().required()?;
            items
                .into_iter()
                .map(|i| i.text().map(to_string).required())
                .collect()
        };
        let small_numbers = |v: Item<'_>| -> Parsed<Vec<u8>> {
            let items = v.array().required()?;
            items
                .into_iter()
                .map(|i| i.key().and_then(|n| n.try_into().ok()).required())
                .collect()
        };
        for (number, v) in numbered(answer)? {
            match number {
                2 => info.extensions = strings(v)?,
                4 => {
                    for (name, value) in named(v)? {
                        if let Some(value) = value.bool() {
                            info.options.push((to_string(name), value));
                        }
                    }
                }
                6 => protocols = small_numbers(v)?,
                // Only that the rest is of the right type.
                1 | 9 | 22 | 26 => drop(strings(v)?),
                3 => drop(v.bytes().filter(|b| b.len() == 16).required()?),
                5 | 7 | 8 | 11 | 13..=18 | 29 => drop(v.unsigned().required()?),
                20 | 23 => drop(
                    v.unsigned()
                        .filter(|n| i64::try_from(*n).is_ok())
                        .required()?,
                ),
                10 => Self::check_algorithms(v)?,
                12 | 24 | 27 => drop(v.bool().required()?),
                19 => drop(v.map().required()?),
                25 | 28 | 30 => drop(v.bytes().required()?),
                31 => drop(small_numbers(v)?),
                _ => {}
            }
        }
        Ok(Self { info, protocols })
    }

    fn check_algorithms(v: Item<'_>) -> Parsed {
        for entry in v.array().required()? {
            let (mut algorithm, mut kind) = (None, None);
            for (name, value) in named(entry)? {
                match name {
                    b"alg" => set_once(&mut algorithm, cose_algorithm(value)?)?,
                    b"type" => set_once(&mut kind, value.text().required()?)?,
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// If somebody says both, that counts as yes for libfido2.
    fn has(&self, name: &str) -> bool {
        self.info.options.iter().any(|(n, v)| n == name && *v)
    }

    fn protocol(&self) -> Option<Protocol> {
        [Protocol::Two, Protocol::One]
            .into_iter()
            .find(|p| self.protocols.contains(&(*p as u8)))
    }
}

fn cose_algorithm(v: Item<'_>) -> Parsed<i32> {
    let n = v
        .negative()
        .and_then(|n| i32::try_from(n).ok())
        .required()?;
    Ok(-n - 1)
}

impl Algorithm {
    /// Whether this is a public key for it, as in RFC 9053
    fn matches(self, key: Item<'_>) -> Parsed {
        let (mut kind, mut algorithm, mut curve) = (None, None, None);
        let mut coordinates = [None; 2];
        for (k, v) in key.map().required()? {
            match (k.key(), k.negative_key()) {
                (Some(1), _) => {
                    kind = Some(
                        v.unsigned()
                            .and_then(|n| i32::try_from(n).ok())
                            .required()?,
                    )
                }
                (Some(3), _) => algorithm = Some(cose_algorithm(v)?),
                (_, Some(0)) => {
                    curve = v.unsigned();
                    coordinates[0] = Some(v);
                }
                (_, Some(1)) => coordinates[1] = Some(v),
                _ => {}
            }
        }
        if algorithm != Some(self as i32) {
            return Err(Malformed);
        }
        let has_size = |v: Option<Item<'_>>, size| {
            v.is_none_or(|v| v.bytes().is_some_and(|b| b.len() == size))
        };
        let valid = match self {
            Self::Es256 => (kind, curve) == (Some(2), Some(1)) && Coordinates::parse(key).is_some(),
            Self::EdDsa => (kind, curve) == (Some(1), Some(6)) && has_size(coordinates[1], 32),
            Self::Rs256 => {
                kind == Some(3) && has_size(coordinates[0], 256) && has_size(coordinates[1], 3)
            }
        };
        if valid { Ok(()) } else { Err(Malformed) }
    }
}

impl Credential<'_> {
    fn encode(&self) -> Vec<(i64, Option<Value>)> {
        let extensions = [
            ("credProtect", self.protection.map(|p| i64::from(p).into())),
            ("hmac-secret", self.hmac_secret.then(|| true.into())),
        ];
        vec![
            (1, Some(self.client_data_hash[..].into())),
            (
                2,
                Some(Value::map([
                    ("id", Some(self.rp_id.into())),
                    ("name", Some(self.rp_name.into())),
                ])),
            ),
            (
                3,
                Some(Value::map([
                    ("id", Some(self.user_id.into())),
                    ("icon", self.user_icon.map(Into::into)),
                    ("name", Some(self.user_name.into())),
                    ("displayName", self.user_display_name.map(Into::into)),
                ])),
            ),
            (
                4,
                Some(Value::Array(vec![Value::map([
                    ("alg", Some((self.algorithm as i64).into())),
                    ("type", Some("public-key".into())),
                ])])),
            ),
            (
                6,
                Some(Value::map(extensions)).filter(|m| !m.is_empty_map()),
            ),
        ]
    }

    /// The ID of the new credential. `INVALID_CBOR` if there is none.
    fn parse_answer(&self, answer: Item<'_>) -> Parsed<Result<Vec<u8>>> {
        let (mut has_format, mut id) = (false, None);
        for (number, v) in numbered(answer)? {
            match number {
                1 => {
                    let format = v.text().required()?;
                    if ![&b"packed"[..], b"fido-u2f", b"none", b"tpm"].contains(&format) {
                        return Err(Malformed);
                    }
                    has_format = true;
                }
                2 => id = Some(self.parse_authenticator_data(v.bytes().required()?)?),
                3 => check_attestation(v)?,
                4 => drop(v.bool().required()?),
                5 => drop(v.bytes().required()?),
                _ => {}
            }
        }
        Ok(id
            .filter(|id: &Vec<u8>| has_format && !id.is_empty())
            .ok_or(Error::INVALID_CBOR))
    }

    /// The ID that is in there. Everything else only has to make sense.
    fn parse_authenticator_data(&self, data: &[u8]) -> Parsed<Vec<u8>> {
        let (flags, rest) = authenticator_data_flags(data)?;
        if flags & FLAG_CREDENTIAL == 0 {
            return Err(Malformed);
        }
        let (_aaguid, rest) = rest.split_first_chunk::<16>().required()?;
        let (size, rest) = rest.split_first_chunk().required()?;
        let (id, rest) = rest
            .split_at_checked(u16::from_be_bytes(*size).into())
            .required()?;
        let (key, rest) = Item::parse(rest).required()?;
        self.algorithm.matches(key)?;
        if flags & FLAG_EXTENSIONS != 0 {
            let (extensions, _) = Item::parse(rest).required()?;
            let mut secret = None;
            for (name, v) in named(extensions)? {
                match name {
                    b"hmac-secret" | b"credBlob" => drop(v.bool().required()?),
                    b"hmac-secret-mc" => set_once(&mut secret, v.bytes().required()?)?,
                    b"credProtect" | b"minPinLength" => drop(v.key().required()?),
                    _ => {}
                }
            }
        }
        Ok(id.to_vec())
    }
}

/// The hash of the relying party's ID, the flags, a counter, and what the flags say
fn authenticator_data_flags(data: &[u8]) -> Parsed<(u8, &[u8])> {
    let (head, rest) = data.split_first_chunk::<37>().required()?;
    Ok((head[32], rest))
}

/// Who made the token, which nobody here wants to know
fn check_attestation(v: Item<'_>) -> Parsed {
    let (mut signature, mut certificates, mut info, mut area) = (None, None, None, None);
    for (name, v) in named(v)? {
        match name {
            b"alg" => {
                // ES256, ES384, RS256, EdDSA, RS1
                if ![-7, -35, -257, -8, -65535].contains(&cose_algorithm(v)?) {
                    return Err(Malformed);
                }
            }
            b"sig" => set_once(&mut signature, v.bytes().required()?)?,
            b"x5c" => {
                let list = v.array().required()?;
                let list: Option<Vec<_>> = list.into_iter().map(Item::bytes).collect();
                // libfido2 only remembers that there was one if there was something in it.
                let list = list.required()?;
                if !list.is_empty() {
                    set_once(&mut certificates, list)?;
                } else if certificates.is_some() {
                    return Err(Malformed);
                }
            }
            b"certInfo" => set_once(&mut info, v.bytes().required()?)?,
            b"pubArea" => set_once(&mut area, v.bytes().required()?)?,
            _ => {}
        }
    }
    Ok(())
}

/// One answer to that
#[derive(Default)]
struct Statement {
    /// The HMAC, encrypted
    secret: Option<Vec<u8>>,
}

impl Statement {
    fn parse(answer: Item<'_>) -> Parsed<Self> {
        let mut s = Self::default();
        for (number, v) in numbered(answer)? {
            match number {
                1 => {
                    let mut id = None;
                    for (name, v) in named(v)? {
                        if name == b"id" {
                            set_once(&mut id, v.bytes().required()?)?;
                        }
                    }
                }
                2 => {
                    let (flags, rest) = authenticator_data_flags(v.bytes().required()?)?;
                    if flags & FLAG_EXTENSIONS != 0 {
                        s.parse_extensions(Item::parse(rest).required()?.0)?;
                    }
                }
                3 | 7 => drop(v.bytes().required()?),
                4 => Self::check_user(v)?,
                _ => {}
            }
        }
        Ok(s)
    }

    fn parse_extensions(&mut self, extensions: Item<'_>) -> Parsed {
        let mut blob = None;
        for (name, v) in named(extensions)? {
            match name {
                b"hmac-secret" => set_once(&mut self.secret, v.bytes().required()?.to_vec())?,
                b"credBlob" => set_once(&mut blob, v.bytes().required()?)?,
                b"thirdPartyPayment" => drop(v.bool().required()?),
                _ => {}
            }
        }
        Ok(())
    }

    fn check_user(v: Item<'_>) -> Parsed {
        let (mut icon, mut user_name, mut display_name, mut id) = (None, None, None, None);
        for (name, v) in named(v)? {
            match name {
                b"icon" => set_once(&mut icon, v.text().required()?)?,
                b"name" => set_once(&mut user_name, v.text().required()?)?,
                b"displayName" => set_once(&mut display_name, v.text().required()?)?,
                b"id" => set_once(&mut id, v.bytes().required()?)?,
                _ => {}
            }
        }
        Ok(())
    }
}

/// How many statements there are, and the first one
fn parse_assertions(answer: Item<'_>) -> Parsed<(u64, Statement)> {
    let count = match numbered(answer)?.into_iter().find(|(n, _)| *n == 5) {
        Some((_, v)) => v
            .unsigned()
            .filter(|n| (1..=ASSERTIONS_MAX).contains(n))
            .required()?,
        None => 1,
    };
    Ok((count, Statement::parse(answer)?))
}

impl Value {
    fn is_empty_map(&self) -> bool {
        matches!(self, Self::Map(m) if m.is_empty())
    }
}

/// Our public key for the token, and what follows from it
type Agreed = (Value, SharedSecret);

/// A token that is open
pub struct Device {
    connection: Box<dyn Connection>,
    /// `None` if it only knows the predecessor of FIDO2.
    details: Option<Details>,
}

impl Device {
    /// `INTERNAL` if there is no such device. The other errors come from the token.
    pub fn open(path: &str) -> Result<Self> {
        if let Some(path) = path.strip_prefix(nfc::PREFIX) {
            let card = nfc::Target::open(path).ok_or(Error::INTERNAL)?;
            Self::at_reader(Box::new(card))
        } else if path.starts_with(pcsc::PREFIX) {
            let card = pcsc::Reader::open(path).ok_or(Error::INTERNAL)?;
            Self::at_reader(Box::new(card))
        } else {
            Self::at_port(Box::new(Hid::open(path).ok_or(Error::INTERNAL)?))
        }
    }

    /// With something else than a file in `/dev`
    pub fn at_port(transport: Box<dyn Transport>) -> Result<Self> {
        let (link, has_ctap2) = Link::open(transport)?;
        Ok(Self::new(Box::new(link), has_ctap2))
    }

    pub fn at_reader(card: Box<dyn Card>) -> Result<Self> {
        let applet = Applet::select(card)?;
        Ok(Self::new(Box::new(applet), true))
    }

    fn new(connection: Box<dyn Connection>, has_ctap2: bool) -> Self {
        let mut d = Self {
            connection,
            details: None,
        };
        if has_ctap2 {
            match d.get_info() {
                Ok(details) => d.details = Some(details),
                Err(e) => {
                    log_debug!("FIDO2: failed to ask what the token can do, assuming U2F: {e}")
                }
            }
        }
        d
    }

    /// `None` if it is no FIDO2 token. This was asked when it was opened.
    pub fn info(&mut self) -> Result<Option<Info>> {
        Ok(self.details.as_ref().map(|d| d.info.clone()))
    }

    fn call(
        &mut self,
        command: u8,
        parameters: Vec<(i64, Option<Value>)>,
        max: usize,
    ) -> Result<Erased> {
        let mut message = vec![command];
        Value::map(parameters).encode(&mut message);
        self.call_raw(&message, max)
    }

    fn call_raw(&mut self, message: &[u8], max: usize) -> Result<Erased> {
        self.connection.send(message)?;
        let answer = self.connection.receive(max)?;
        let status = *answer.first().ok_or(Error::RX)?;
        Error::from_status(status).inspect_err(|e| {
            log_debug!(
                "FIDO2: command {:#04x} failed with {status:#04x}, {e}",
                message[0]
            );
        })?;
        Ok(Erased::from(answer[1..].to_vec()))
    }

    fn get_info(&mut self) -> Result<Details> {
        let answer = self.call_raw(&[GET_INFO], MESSAGE_MAX)?;
        parse(&answer, Details::parse)
    }

    /// How often one can still enter the PIN before the token refuses it for good. 0 if it does not say.
    pub fn pin_retries(&mut self) -> Result<i32> {
        let parameters = vec![(1, Some(1.into())), (2, Some(GET_PIN_RETRIES.into()))];
        let answer = self.call(CLIENT_PIN, parameters, MESSAGE_MAX)?;
        parse(&answer, |a| {
            match numbered(a)?.into_iter().find(|(n, _)| *n == 3) {
                Some((_, v)) => v.unsigned().and_then(|n| n.try_into().ok()).required(),
                None => Ok(0),
            }
        })
    }

    /// `INTERNAL` whatever goes wrong.
    fn agree(&mut self) -> Result<Agreed> {
        let mut agree = || {
            let protocol = self
                .details
                .as_ref()
                .and_then(Details::protocol)
                .ok_or(Error::INTERNAL)?;
            let parameters = vec![
                (1, Some((protocol as i64).into())),
                (2, Some(GET_KEY_AGREEMENT.into())),
            ];
            let answer = self.call(CLIENT_PIN, parameters, MESSAGE_MAX)?;
            let key = parse(&answer, |a| {
                match numbered(a)?.into_iter().find(|(n, _)| *n == 1) {
                    Some((_, v)) => Coordinates::parse(v).required(),
                    None => Ok(Coordinates::default()),
                }
            })?;
            SharedSecret::agree(protocol, &key)
        };
        agree().map_err(|e| {
            log_debug!("FIDO2: failed to agree on a key with the token: {e}");
            Error::INTERNAL
        })
    }

    /// Whether to verify the user before the command, for which a token is needed that proves it. Without a PIN the authenticator
    /// does it in its own way, such as with a fingerprint. Old ones do that in the course of the command.
    fn wants_token(&self, pin: Option<&str>, uv: Option<bool>) -> bool {
        pin.is_some()
            || (uv == Some(true)
                && self
                    .details
                    .as_ref()
                    .is_some_and(|i| i.has("pinUvAuthToken")))
    }

    fn get_token(
        &mut self,
        agreed: &Agreed,
        pin: Option<&str>,
        permission: i64,
        rp_id: &str,
    ) -> Result<Erased> {
        let (key, secret) = agreed;
        let info = self.details.as_ref().ok_or(Error::INTERNAL)?;
        let permissions = info.has("pinUvAuthToken");
        let pin_hash = match pin {
            Some("") => return Err(Error::INVALID_ARGUMENT),
            Some(pin) => Some(secret.encrypt(&hash_pin(pin))?),
            None if permissions && info.has("uv") => None,
            None => return Err(Error::PIN_REQUIRED),
        };
        let subcommand = match (permissions, &pin_hash) {
            (false, _) => GET_PIN_TOKEN,
            (true, Some(_)) => GET_TOKEN_USING_PIN,
            (true, None) => GET_TOKEN_USING_UV,
        };
        let parameters = vec![
            (1, Some((secret.protocol() as i64).into())),
            (2, Some(subcommand.into())),
            (3, Some(key.clone())),
            (6, pin_hash.map(Value::Bytes)),
            (9, permissions.then(|| permission.into())),
            (10, permissions.then(|| rp_id.into())),
        ];
        let answer = self.call(CLIENT_PIN, parameters, MESSAGE_MAX)?;
        let token = parse(&answer, |a| {
            match numbered(a)?.into_iter().find(|(n, _)| *n == 2) {
                Some((_, v)) => v.bytes().map(<[u8]>::to_vec).required(),
                None => Ok(Vec::new()),
            }
        })?;
        secret.decrypt(&token).ok_or(Error::RX)
    }

    /// The proof for a command that the user was verified, and how it was made
    fn prove(
        &mut self,
        agreed: &Agreed,
        pin: Option<&str>,
        permission: i64,
        rp_id: &str,
        client_data_hash: &[u8; 32],
    ) -> Result<[Value; 2]> {
        let token = self.get_token(agreed, pin, permission, rp_id)?;
        let protocol = agreed.1.protocol();
        let mac = authenticate(protocol, &token, client_data_hash);
        Ok([Value::Bytes(mac), (protocol as i64).into()])
    }

    /// Makes a key pair on the token, and returns its ID. The user has to touch the token.
    pub fn make_credential(&mut self, c: &Credential<'_>, pin: Option<&str>) -> Result<Vec<u8>> {
        if self.details.is_none() {
            return Err(Error::UNSUPPORTED_OPTION);
        }
        let mut proof = None;
        if self.wants_token(pin, c.uv) {
            let agreed = self.agree()?;
            let permission = PERMISSION_MAKE_CREDENTIAL;
            proof = Some(self.prove(&agreed, pin, permission, c.rp_id, c.client_data_hash)?);
        }
        let uv = c.uv.filter(|_| proof.is_none());
        let [mac, protocol] = proof.map_or([None, None], |p| p.map(Some));
        let mut parameters = c.encode();
        parameters.extend([
            (7, options([("rk", c.rk), ("uv", uv)])),
            (8, mac),
            (9, protocol),
        ]);
        let answer = self.call(MAKE_CREDENTIAL, parameters, MESSAGE_MAX_CREDENTIAL)?;
        parse(&answer, |a| c.parse_answer(a))?
    }

    /// Asks for a proof that the token has the credential, which nobody here looks at, and returns the HMAC of the salt if there is
    /// one. Whoever only wants to know if the credential is there says no to `up`: then the user need not do anything.
    pub fn get_assertion(
        &mut self,
        a: &Assertion<'_>,
        pin: Option<&str>,
    ) -> Result<Option<Erased>> {
        if self.details.is_none() {
            return Err(Error::UNSUPPORTED_OPTION);
        }
        let wants_token = self.wants_token(pin, a.uv);
        let mut agreed = None;
        if a.salt.is_some() || wants_token {
            agreed = Some(self.agree()?);
        }
        let mut hmac = None;
        if let (Some(salt), Some((key, secret))) = (a.salt, &agreed) {
            let salt = secret.encrypt(salt)?;
            let mac = secret.authenticate(&salt);
            // The number of the protocol is only there from CTAP 2.1 on.
            let protocol = Some(secret.protocol() as i64).filter(|p| *p != 1);
            hmac = Some(Value::map([
                (1, Some(key.clone())),
                (2, Some(Value::Bytes(salt))),
                (3, Some(Value::Bytes(mac))),
                (4, protocol.map(Into::into)),
            ]));
        }
        let mut proof = None;
        if let Some(agreed) = agreed.as_ref().filter(|_| wants_token) {
            let permission = PERMISSION_GET_ASSERTION;
            proof = Some(self.prove(agreed, pin, permission, a.rp_id, a.client_data_hash)?);
        }
        let uv = a.uv.filter(|_| proof.is_none());
        let [mac, protocol] = proof.map_or([None, None], |p| p.map(Some));
        let credential = Value::map([
            ("id", Some(a.credential_id.into())),
            ("type", Some("public-key".into())),
        ]);
        let parameters = vec![
            (1, Some(a.rp_id.into())),
            (2, Some(a.client_data_hash[..].into())),
            (3, Some(Value::Array(vec![credential]))),
            (4, hmac.map(|h| Value::map([("hmac-secret", Some(h))]))),
            (5, options([("up", a.up), ("uv", uv)])),
            (6, mac),
            (7, protocol),
        ];
        let answer = self.call(GET_ASSERTION, parameters, MESSAGE_MAX)?;
        let (count, first) = parse(&answer, parse_assertions)?;

        let decrypt = |s: Statement| match (&agreed, s.secret) {
            (Some((_, secret)), Some(encrypted)) if a.salt.is_some() => {
                secret.decrypt(&encrypted).map(Some).ok_or(Error::INTERNAL)
            }
            _ => Ok(None),
        };
        // There should be one, since we name the credential. Others have to be fetched, or the next command would fail.
        let mut others = Ok(());
        for _ in 1..count {
            let answer = self.call_raw(&[GET_NEXT_ASSERTION], MESSAGE_MAX)?;
            others = others.and(decrypt(parse(&answer, Statement::parse)?).map(drop));
        }
        others.and(decrypt(first))
    }
}

/// Those that we have an opinion about, `None` if there is none
fn options(all: [(&'static str, Option<bool>); 2]) -> Option<Value> {
    let map = Value::map(all.map(|(name, value)| (name, value.map(Into::into))));
    Some(map).filter(|m| !m.is_empty_map())
}

/// `cbor_parse_reply()`, after the status
fn parse<'a, T>(answer: &'a [u8], f: impl FnOnce(Item<'a>) -> Parsed<T>) -> Result<T> {
    let (item, _) = Item::parse(answer).ok_or(Error::RX_NOT_CBOR)?;
    f(item).map_err(|Malformed| {
        log_debug!("FIDO2: the token has answered something that does not make sense.");
        Error::RX_INVALID_CBOR
    })
}
