//! A token made of software, and what becomes of its answers

use crate::rust::Device;
use crate::rust::frame::{CMD_CBOR, CMD_INIT, Link, REPORT_MAX, REPORT_MIN, Transport};
use crate::rust::nfc::Card;
use crate::rust::pcsc::{Daemon, Reader as SmartCardReader};
use crate::tests::authenticator::{Authenticator, Fault, Random, Settings};
use crate::tests::card::{Contactless, Direct};
use crate::tests::pcscd::{Pcscd, State, Trouble};
use crate::tests::reader::Reader;
use crate::tests::vpcd::VirtualCard;
use crate::{Algorithm, Assertion, Credential, DeviceInfo, Error, Info, Result};
use sd_basic::memory_util::Erased;
use std::io::Write;
use std::os::unix::net::UnixStream;

mod authenticator;
mod card;
mod library;
mod pcscd;
mod reader;
mod vpcd;
mod wiredata;

pub use authenticator::decode;

#[derive(Clone, Debug)]
struct MakeCredential {
    rp_id: String,
    rp_name: String,
    user_id: Vec<u8>,
    user_name: String,
    user_display_name: Option<String>,
    user_icon: Option<String>,
    algorithm: Algorithm,
    hmac_secret: bool,
    protection: Option<u8>,
    rk: Option<bool>,
    uv: Option<bool>,
    pin: Option<String>,
}

#[derive(Clone, Debug)]
struct GetAssertion {
    rp_id: String,
    credential_id: Vec<u8>,
    salt: Option<Vec<u8>>,
    up: Option<bool>,
    uv: Option<bool>,
    pin: Option<String>,
}

#[derive(Clone, Debug)]
enum Operation {
    Retries,
    MakeCredential(MakeCredential),
    GetAssertion(GetAssertion),
}

/// Errors are the numbers of libfido2.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Outcome {
    Retries(Result<i32>),
    Credential(Result<Vec<u8>>),
    Assertion(Result<Option<Vec<u8>>>),
}

/// What both ways can do
trait Token: Sized {
    fn info(&mut self) -> Result<Option<Info>>;
    fn pin_retries(&mut self) -> Result<i32>;
    fn make_credential(&mut self, c: &Credential<'_>, pin: Option<&str>) -> Result<Vec<u8>>;
    fn get_assertion(&mut self, a: &Assertion<'_>, pin: Option<&str>) -> Result<Option<Erased>>;

    fn run(&mut self, operations: &[Operation]) -> (Result<Option<Info>>, Vec<Outcome>) {
        let info = self.info();
        // systemd does not go on with one that has U2F only.
        let operations = if matches!(info, Ok(Some(_))) {
            operations
        } else {
            &[]
        };
        let outcomes = operations.iter().map(|o| o.run(self)).collect();
        (info, outcomes)
    }
}

macro_rules! token {
    ($device:ty) => {
        impl Token for $device {
            fn info(&mut self) -> Result<Option<Info>> {
                self.info()
            }
            fn pin_retries(&mut self) -> Result<i32> {
                self.pin_retries()
            }
            fn make_credential(
                &mut self,
                c: &Credential<'_>,
                pin: Option<&str>,
            ) -> Result<Vec<u8>> {
                self.make_credential(c, pin)
            }
            fn get_assertion(
                &mut self,
                a: &Assertion<'_>,
                pin: Option<&str>,
            ) -> Result<Option<Erased>> {
                self.get_assertion(a, pin)
            }
        }
    };
}
token!(Device);
token!(crate::library::Device);

impl Operation {
    fn random(r: &mut Random) -> Self {
        let pin = r
            .pick(&[
                None,
                None,
                Some("1234"),
                Some("1234"),
                Some("9999"),
                Some(""),
            ])
            .map(str::to_owned);
        let option = [None, Some(false), Some(true)];
        let rp_id = r
            .pick(&["io.systemd.cryptsetup", "io.systemd.home", "x"])
            .to_owned();
        match r.below(5) {
            0 => Self::Retries,
            1 | 2 => {
                let size = 1 + r.below(64);
                let icon = "https://example.com/".to_owned() + &"i".repeat(r.below(300));
                Self::MakeCredential(MakeCredential {
                    rp_id,
                    rp_name: r.pick(&["Encrypted Volume", "", "Größe"]).to_owned(),
                    user_id: r.bytes(size),
                    user_name: r.pick(&["/dev/vdb", "somebody"]).to_owned(),
                    user_display_name: r.pick(&[None, Some("Some Body")]).map(str::to_owned),
                    user_icon: r.pick(&[None, Some(icon)]),
                    algorithm: r.pick(&[Algorithm::Es256, Algorithm::EdDsa, Algorithm::Rs256]),
                    hmac_secret: !r.one_in(4),
                    protection: r.pick(&[None, Some(1), Some(3)]),
                    rk: r.pick(&option),
                    uv: r.pick(&option),
                    pin,
                })
            }
            _ => {
                let size = r.pick(&[1, 16, 64, 255, 500]);
                let salt = r.pick(&[None, Some(32), Some(32), Some(32), Some(64)]);
                Self::GetAssertion(GetAssertion {
                    rp_id,
                    credential_id: [vec![if r.one_in(6) { 1 } else { 2 }], r.bytes(size)].concat(),
                    salt: salt.map(|n| r.bytes(n)),
                    up: r.pick(&option),
                    uv: r.pick(&option),
                    pin,
                })
            }
        }
    }

    fn run(&self, d: &mut impl Token) -> Outcome {
        let hash = &[0; 32];
        match self {
            Self::Retries => Outcome::Retries(d.pin_retries()),
            Self::MakeCredential(c) => {
                let credential = Credential {
                    client_data_hash: hash,
                    rp_id: &c.rp_id,
                    rp_name: &c.rp_name,
                    user_id: &c.user_id,
                    user_name: &c.user_name,
                    user_display_name: c.user_display_name.as_deref(),
                    user_icon: c.user_icon.as_deref(),
                    algorithm: c.algorithm,
                    hmac_secret: c.hmac_secret,
                    protection: c.protection,
                    rk: c.rk,
                    uv: c.uv,
                };
                Outcome::Credential(d.make_credential(&credential, c.pin.as_deref()))
            }
            Self::GetAssertion(g) => {
                let mut a = Assertion::new(hash, &g.rp_id, &g.credential_id).unwrap();
                if let Some(salt) = &g.salt {
                    a.set_salt(salt).unwrap();
                }
                (a.up, a.uv) = (g.up, g.uv);
                let r = d.get_assertion(&a, g.pin.as_deref());
                Outcome::Assertion(r.map(|s| s.map(|s| s.to_vec())))
            }
        }
    }
}

/// Lets a test look at what a device has when it is done with it.
struct Shared(std::rc::Rc<std::cell::RefCell<Authenticator>>);

impl Transport for Shared {
    fn read(&mut self, report: &mut [u8]) -> Option<()> {
        self.0.borrow_mut().read(report)
    }

    fn write(&mut self, report: &[u8]) -> Option<()> {
        self.0.borrow_mut().write(report)
    }
}

type Conversation = (Result<Option<Info>>, Vec<Outcome>);

fn converse<T: Token>(device: Result<T>, operations: &[Operation]) -> Conversation {
    match device {
        Ok(mut d) => d.run(operations),
        Err(e) => (Err(e), Vec::new()),
    }
}

/// Our way
fn run(a: Authenticator, operations: &[Operation]) -> (Authenticator, Conversation) {
    let a = std::rc::Rc::new(std::cell::RefCell::new(a));
    let r = converse(Device::at_port(Box::new(Shared(a.clone()))), operations);
    (std::rc::Rc::into_inner(a).unwrap().into_inner(), r)
}

/// The same questions to the same token, sound and damaged, asked by libfido2 and by us
#[test]
#[ignore = "needs libfido2"]
fn comparison() {
    let theirs = |mut a: Authenticator, operations: &[Operation]| {
        let r = library::with_device(&mut a, |d| converse(d, operations));
        (a, r)
    };
    compare(number("N", 5000), theirs, run);
}

/// The same at a reader, with a driver of the kernel in between
#[test]
#[ignore = "needs libfido2, root in a VM, and /dev/virtual_nci"]
fn comparison_at_a_reader() {
    let reader = Reader::new();
    let path = format!("nfc:/{}", reader.syspath);
    let part = |a: &Authenticator| [256, 240, 100, 17][a.settings().seed as usize / 2 % 4];
    let theirs = |a: Authenticator, operations: &[Operation]| {
        let part = part(&a);
        reader.with_token(a, part, || {
            converse(crate::library::Device::open(&path), operations)
        })
    };
    let ours = |a: Authenticator, operations: &[Operation]| {
        let part = part(&a);
        reader.with_token(a, part, || converse(Device::open(&path), operations))
    };
    let list = |devices: fn() -> Result<Vec<DeviceInfo>>| {
        let a = Authenticator::new(&Settings::good(&[2], true));
        reader.with_token(a, 256, devices).1.unwrap()
    };
    let there = list(crate::library::devices);
    assert_eq!(there.len(), 1);
    assert_eq!(there[0].path, path);
    assert_eq!(list(crate::rust::devices), there);
    // Nothing in front of it
    for devices in [crate::rust::devices, crate::library::devices] {
        assert_eq!(devices(), Ok(vec![]));
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    compare(number("N", 300), theirs, ours);
}

/// Whether this is a process for one test. If not it runs that test in one. libpcsclite never looks again where its daemon is, and the
/// daemon is not the same for all tests.
fn is_alone(test: &str) -> bool {
    const ALONE: &str = "SD_FIDO2_ALONE";
    if std::env::var_os(ALONE).is_some() {
        return true;
    }
    let mut c = std::process::Command::new(std::env::current_exe().unwrap());
    c.args(["--ignored", "--exact", "--nocapture"]);
    c.arg(format!("tests::{test}")).env(ALONE, "1");
    assert!(c.status().unwrap().success());
    false
}

/// The same at a reader for smart cards. libpcsclite and ours speak to the same daemon, which is not always right.
#[test]
#[ignore = "needs libfido2"]
fn comparison_at_a_smart_card_reader() {
    if !is_alone("comparison_at_a_smart_card_reader") {
        return;
    }
    let pcscd = Pcscd::new();
    let state = |a: Authenticator| {
        let n = a.settings().seed as usize / 2;
        let part = [256, 240, 100, 17][n % 4];
        let mut state = State::new([6, 6, 5, 4][n / 4 % 4], Some(Contactless::new(a, part)));
        let after = 1 + n / 16 % 3;
        state.trouble = match n / 256 % 32 {
            0 => Trouble::Protocol,
            1 => Trouble::Removed(after),
            2 => Trouble::Short(after, n / 8192 % 4),
            3 => Trouble::Long(after),
            _ => Trouble::None,
        };
        state
    };
    let path = "pcsc://slot0";
    let theirs = |a: Authenticator, operations: &[Operation]| {
        let device = || crate::library::Device::open(path);
        pcscd.with_token(state(a), || converse(device(), operations))
    };
    let ours = |a: Authenticator, operations: &[Operation]| {
        pcscd.with_token(state(a), || converse(Device::open(path), operations))
    };
    compare(number("N", 3000), theirs, ours);

    // Somebody has the card for himself every now and then.
    let busy = |a: Authenticator| {
        let mut state = state(a);
        state.trouble = Trouble::Busy;
        state
    };
    let theirs = |a: Authenticator, operations: &[Operation]| {
        let device = || crate::library::Device::open(path);
        pcscd.with_token(busy(a), || converse(device(), operations))
    };
    let ours = |a: Authenticator, operations: &[Operation]| {
        pcscd.with_token(busy(a), || converse(Device::open(path), operations))
    };
    compare(3, theirs, ours);

    // All that is there
    let list =
        |minor, readers: &[Option<&str>], card_at, devices: fn() -> Result<Vec<DeviceInfo>>| {
            let a = Authenticator::new(&Settings::good(&[2], true));
            let mut state = State::new(minor, Some(Contactless::new(a, 256)));
            state.readers = readers.iter().map(|r| r.map(str::to_owned)).collect();
            state.card_at = card_at;
            pcscd.with_token(state, devices).1.unwrap()
        };
    let nine = ["a", "b", "c", "d", "e", "f", "g", "h", "i"].map(Some);
    let long = "x".repeat(127);
    for minor in [4, 5, 6] {
        for (readers, card_at, found) in [
            (
                &[Some("Größe 00 00")][..],
                0,
                Some(("pcsc://slot0", "Größe 00 00")),
            ),
            (
                &[Some("a"), None, Some("b")],
                2,
                Some(("pcsc://slot1", "b")),
            ),
            (&[Some("a"), Some("b")], 0, Some(("pcsc://slot0", "a"))),
            (&[Some(&long)], 0, Some(("pcsc://slot0", &long))),
            (&nine, 7, Some(("pcsc://slot7", "h"))),
            (&nine, 8, None),
            (&[], 0, None),
        ] {
            let theirs = list(minor, readers, card_at, crate::library::devices);
            assert_eq!(list(minor, readers, card_at, crate::rust::devices), theirs);
            let found = found.map(|(path, product)| DeviceInfo {
                path: path.into(),
                manufacturer: "PC/SC".into(),
                product: product.into(),
            });
            assert_eq!(theirs, Vec::from_iter(found));
        }
    }
    pcscd.state().card = None;
    for path in [
        "pcsc://slot0",
        "pcsc://slot1",
        "pcsc://slot8",
        "pcsc://slot",
        "pcsc://slotx",
        "pcsc:",
    ] {
        for r in [
            crate::library::Device::open(path).err(),
            Device::open(path).err(),
        ] {
            assert_eq!(r, Some(Error::INTERNAL), "{path}");
        }
    }
}

/// The same with pcscd itself, and with the token in a virtual reader
#[test]
#[ignore = "needs libfido2, and pcscd with the driver vpcd in a VM"]
fn comparison_with_pcscd() {
    if !is_alone("comparison_with_pcscd") {
        return;
    }
    let card = VirtualCard::insert();
    let list = |devices: fn() -> Result<Vec<DeviceInfo>>| {
        let a = Authenticator::new(&Settings::good(&[2], true));
        card.with_token(a, 256, devices).1.unwrap()
    };
    // pcscd looks for cards every now and then.
    let mut there = Vec::new();
    for _ in 0..100 {
        there = list(crate::library::devices);
        if !there.is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    println!("{there:?}");
    assert_eq!(there.len(), 1);
    assert_eq!(there[0].path, "pcsc://slot0");
    assert_eq!(list(crate::rust::devices), there);
    // A card that is no token
    for devices in [crate::rust::devices, crate::library::devices] {
        assert_eq!(devices(), Ok(vec![]));
    }

    let path = "pcsc://slot0";
    let part = |a: &Authenticator| [256, 240, 100, 17][a.settings().seed as usize / 2 % 4];
    let theirs = |a: Authenticator, operations: &[Operation]| {
        let part = part(&a);
        let device = || crate::library::Device::open(path);
        card.with_token(a, part, || converse(device(), operations))
    };
    let ours = |a: Authenticator, operations: &[Operation]| {
        let part = part(&a);
        card.with_token(a, part, || converse(Device::open(path), operations))
    };
    compare(number("N", 1000), theirs, ours);
}

/// From the environment
fn number(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |s| s.parse().unwrap())
}

/// Both get a token, and return it when they are done.
fn compare(
    rounds: u64,
    theirs: impl Fn(Authenticator, &[Operation]) -> (Authenticator, Conversation),
    ours: impl Fn(Authenticator, &[Operation]) -> (Authenticator, Conversation),
) {
    // To look at one again
    let only = std::env::var("ROUND")
        .ok()
        .map(|s| s.parse::<u64>().unwrap());
    let mut r = Random(number("SEED", 1) ^ 0x9e37_79b9_7f4a_7c15);
    let mut n = std::collections::BTreeMap::<String, usize>::new();
    let mut differences = 0;
    for round in 0..rounds {
        let s = Settings::random(&mut r);
        let operations: Vec<_> = (0..1 + r.below(3))
            .map(|_| Operation::random(&mut r))
            .collect();
        let mut fault = || match r.below(8) {
            0 => Fault::Status(r.pick(&[
                1, 0x26, 0x2b, 0x31, 0x32, 0x34, 0x3a, 0x3b, 0x3c, 0x7f, 0x99, 0xff,
            ])),
            1 => Fault::Frames,
            2..=5 => Fault::Change,
            _ => Fault::Damage,
        };
        let mut a = Authenticator::new(&s);
        match round % 8 {
            0 | 1 => {}
            2 => a.info_fault = Some(fault()),
            _ => a.fault = Some((0, fault())),
        }
        let mut b = Authenticator::new(&s);
        if let Some((n, _)) = &mut a.fault {
            *n = 1 + r.below(2 * operations.len() + 1);
        }
        (b.fault, b.info_fault) = (a.fault, a.info_fault);

        if only.is_some_and(|only| only != round) {
            continue;
        }
        let (a, theirs) = theirs(a, &operations);
        let (b, ours) = ours(b, &operations);
        let kind = match (a.fault, a.info_fault) {
            (None, None) => "sound",
            (Some((_, Fault::Status(_))), _) | (_, Some(Fault::Status(_))) => "refusing",
            (Some((_, Fault::Frames)), _) | (_, Some(Fault::Frames)) => "with wrong reports",
            (Some((_, Fault::Change)), _) | (_, Some(Fault::Change)) => {
                "with something else in an answer"
            }
            _ => "with other bytes in an answer",
        };
        for o in &theirs.1 {
            let (what, success) = match o {
                Outcome::Retries(r) => ("retries", r.is_ok()),
                Outcome::Credential(r) => ("credentials", r.is_ok()),
                Outcome::Assertion(r) => ("assertions", r.is_ok()),
            };
            *n.entry(format!(
                "{kind}, {what}: {}",
                if success { "success" } else { "error" }
            ))
            .or_default() += 1;
        }
        if theirs.0.is_err() || theirs.1.is_empty() {
            *n.entry(format!("{kind}: not opened")).or_default() += 1;
        }
        // Random, if the answer was not encrypted
        let comparable = |mut r: (Result<Option<Info>>, Vec<Outcome>)| {
            for (o, outcome) in operations.iter().zip(&mut r.1) {
                if let (Operation::GetAssertion(g), Outcome::Assertion(Ok(Some(s)))) = (o, outcome)
                {
                    let expected = a.secret(&g.credential_id, g.salt.as_ref().unwrap());
                    if *s != expected {
                        assert!(a.fault.is_some(), "the secret is wrong: {o:?} with {s:?}");
                        s.fill(0);
                    }
                }
            }
            r
        };
        let (theirs, ours) = (comparable(theirs), comparable(ours));
        assert!(
            b.violations.is_empty(),
            "{:?} from {s:?} {operations:?}",
            b.violations
        );
        // docs/DEVIATIONS.md, "Libraries and features"
        if b.promises_many {
            assert!(
                ours.1
                    .contains(&Outcome::Assertion(Err(Error::RX_INVALID_CBOR)))
            );
            continue;
        }
        if theirs != ours || a.log != b.log {
            let same = a.log.iter().zip(&b.log).take_while(|(a, b)| a == b).count();
            let difference = format!(
                "round {round}, {kind} {:?} {:?}\n  {s:?}\n  libfido2 {theirs:?}\n  ours     {ours:?}\n  question {same} of {} and {}: {}",
                a.fault,
                a.info_fault,
                a.log.len(),
                b.log.len(),
                if a.log == b.log {
                    String::new()
                } else {
                    format!("{:02x?}\n  {:02x?}", a.log.get(same), b.log.get(same))
                },
            );
            differences += 1;
            // Some, not all: one mistake has many.
            if differences <= 5 {
                println!("{difference}");
            }
        }
    }
    println!("{rounds} tokens");
    for (what, n) in n {
        println!("{n:8} {what}");
    }
    println!("{differences} differences");
    assert_eq!(differences, 0);
}

#[test]
#[ignore = "needs libfido2"]
fn names_of_errors() {
    for code in (-20..0).chain(1..300) {
        assert_eq!(
            Error::from_code(code).to_string(),
            library::error_name(code)
        );
    }
}

/// At a port, or at a reader with this much in one answer
fn token(protocols: &[u8], modern: bool, part: Option<usize>) -> Device {
    let a = Authenticator::new(&Settings::good(protocols, modern));
    match part {
        None => Device::at_port(Box::new(a)),
        Some(part) => Device::at_reader(Box::new(Direct(Contactless::new(a, part), None))),
    }
    .unwrap()
}

fn credential() -> Credential<'static> {
    Credential {
        client_data_hash: &[0; 32],
        rp_id: "io.systemd.cryptsetup",
        rp_name: "Encrypted Volume",
        user_id: b"/dev/vdb",
        user_name: "/dev/vdb",
        user_display_name: None,
        user_icon: None,
        algorithm: Algorithm::Es256,
        hmac_secret: true,
        protection: Some(3),
        rk: Some(false),
        uv: None,
    }
}

#[test]
fn secret_of_a_new_credential() {
    for ((protocols, modern), part) in [
        (&[1][..], false),
        (&[1], true),
        (&[2], true),
        (&[2, 1], false),
        (&[1, 2], true),
    ]
    .into_iter()
    .flat_map(|(p, m)| [None, Some(256), Some(1)].map(|part| ((p, m), part)))
    {
        let mut d = token(protocols, modern, part);
        let info = d.info().unwrap().unwrap();
        assert_eq!(info.extensions, ["credProtect", "hmac-secret"]);
        assert!(info.options.contains(&("clientPin".into(), true)));
        assert_eq!(d.pin_retries(), Ok(8));

        let c = credential();
        assert_eq!(d.make_credential(&c, Some("9999")), Err(Error::PIN_INVALID));
        assert_eq!(
            d.make_credential(&c, Some("")),
            Err(Error::INVALID_ARGUMENT)
        );
        let id = d.make_credential(&c, Some("1234")).unwrap();
        assert_eq!(id.len(), 64);

        let salt = [5; 64];
        let mut a = Assertion::new(&[0; 32], c.rp_id, &id).unwrap();
        a.up = Some(false);
        assert_eq!(d.get_assertion(&a, None), Ok(None));
        let expected = Authenticator::new(&Settings::good(protocols, modern));
        for salt in [&salt[..32], &salt] {
            a.set_salt(salt).unwrap();
            for pin in [None, Some("1234")] {
                let secret = d.get_assertion(&a, pin).unwrap().unwrap();
                assert_eq!(secret[..], expected.secret(&id, salt));
            }
        }
        a.credential_id = &[1, 2, 3];
        assert_eq!(d.get_assertion(&a, None), Err(Error::NO_CREDENTIALS));
        // This token has no other way than the PIN to verify the user.
        a.uv = Some(true);
        let expected = if modern {
            Error::PIN_REQUIRED
        } else {
            Error::NO_CREDENTIALS
        };
        assert_eq!(d.get_assertion(&a, None), Err(expected));

        assert_eq!(a.set_salt(&salt[..31]), Err(Error::INVALID_ARGUMENT));
        assert_eq!(
            Assertion::new(&[0; 32], "x", &[]).unwrap_err(),
            Error::INVALID_ARGUMENT
        );
    }
}

#[test]
fn a_token_without_fido2() {
    let mut s = Settings::good(&[1], true);
    s.ctap2 = false;
    let mut d = Device::at_port(Box::new(Authenticator::new(&s))).unwrap();
    assert_eq!(d.info(), Ok(None));
    assert_eq!(
        d.make_credential(&credential(), None),
        Err(Error::UNSUPPORTED_OPTION)
    );
}

/// Gives back the reports that it got.
struct Echo {
    sizes: (usize, usize),
    reports: std::collections::VecDeque<Vec<u8>>,
}

impl Transport for Echo {
    fn report_sizes(&self) -> (usize, usize) {
        self.sizes
    }

    fn read(&mut self, report: &mut [u8]) -> Option<()> {
        report.copy_from_slice(&self.reports.pop_front()?);
        Some(())
    }

    fn write(&mut self, report: &[u8]) -> Option<()> {
        self.reports.push_back(report[1..].to_vec());
        Some(())
    }
}

#[test]
fn reports_of_all_sizes() {
    let link = |n, m| {
        Link::new(Box::new(Echo {
            sizes: (n, m),
            reports: [].into(),
        }))
    };
    for size in REPORT_MIN..=REPORT_MAX {
        let mut l = link(size, size).unwrap();
        // The first report, and then up to 128 more
        let longest = size - 7 + 128 * (size - 5);
        for n in [0, 1, size - 7, size - 6, size, 2 * size, longest] {
            let message: Vec<_> = (0..n).map(|i| i as u8).collect();
            l.send(CMD_CBOR, &message).unwrap();
            assert_eq!(l.receive(CMD_CBOR, n).unwrap()[..], message);
            l.send(CMD_CBOR, &message).unwrap();
            if n > 0 {
                assert_eq!(l.receive(CMD_CBOR, n - 1), Err(Error::RX));
            } else {
                assert_eq!(l.receive(CMD_INIT, n), Err(Error::RX));
            }
            // What is left of it
            l = link(size, size).unwrap();
        }
        assert_eq!(l.send(CMD_CBOR, &vec![0; longest + 1]), Err(Error::TX));
    }
    assert_eq!(link(REPORT_MIN - 1, 64).err(), Some(Error::RX));
    assert_eq!(link(64, REPORT_MAX + 1).err(), Some(Error::TX));
}

/// The first reader of the daemon at the other end of a socket
fn at_smart_card_reader(socket: UnixStream) -> std::io::Result<SmartCardReader> {
    let mut daemon = Daemon::with(socket)?;
    let readers = daemon.readers()?;
    daemon.open(readers.first().ok_or(std::io::ErrorKind::NotFound)?)
}

/// Does something with a token at a daemon, and returns what this said.
fn with_pcscd(state: State, f: impl FnOnce(UnixStream)) -> Vec<u8> {
    let (ours, theirs) = UnixStream::pair().unwrap();
    let state = std::sync::Mutex::new(state);
    let said = std::thread::scope(|s| {
        let daemon = s.spawn(|| {
            let mut said = Vec::new();
            pcscd::serve(&state, theirs, &mut said);
            said
        });
        f(ours);
        daemon.join().unwrap()
    });
    let state = state.into_inner().unwrap();
    assert!(state.violations.is_empty(), "{:?}", state.violations);
    assert_eq!(state.open_cards, 0);
    said
}

fn secret_of_a_card(minor: u32) -> Vec<u8> {
    let settings = Settings::good(&[2, 1], true);
    let expected = Authenticator::new(&settings);
    let card = Contactless::new(Authenticator::new(&settings), 100);
    with_pcscd(State::new(minor, Some(card)), |socket| {
        let card = at_smart_card_reader(socket).unwrap();
        let mut d = Device::at_reader(Box::new(card)).unwrap();
        let c = credential();
        let id = d.make_credential(&c, Some("1234")).unwrap();
        let mut a = Assertion::new(&[0; 32], c.rp_id, &id).unwrap();
        a.set_salt(&[5; 32]).unwrap();
        let secret = d.get_assertion(&a, Some("1234")).unwrap().unwrap();
        assert_eq!(secret[..], expected.secret(&id, &[5; 32]));
    })
}

#[test]
fn smart_card_readers() {
    for minor in [4, 5, 6] {
        secret_of_a_card(minor);
    }
    // One without a card, and none
    for (readers, card_at) in [(vec![Some("a".to_owned())], 1), (vec![], 0)] {
        let card = Contactless::new(Authenticator::new(&Settings::good(&[2], true)), 256);
        let mut state = State::new(6, Some(card));
        (state.readers, state.card_at) = (readers, card_at);
        with_pcscd(state, |socket| {
            assert!(at_smart_card_reader(socket).is_err())
        });
    }
}

/// A daemon that says this, whatever it is asked
fn with_answers<T>(answers: &[u8], f: impl FnOnce(std::io::Result<SmartCardReader>) -> T) -> T {
    let (ours, mut theirs) = UnixStream::pair().unwrap();
    theirs.write_all(answers).unwrap();
    theirs.shutdown(std::net::Shutdown::Write).unwrap();
    // It has to be there until the end, or the questions would fail.
    let r = f(at_smart_card_reader(ours));
    drop(theirs);
    r
}

#[test]
fn daemons_that_lie() {
    let words = |w: &[u32]| -> Vec<u8> { w.iter().flat_map(|w| w.to_ne_bytes()).collect() };
    let error =
        |answers: &[&[u8]]| with_answers(&answers.concat(), |r| r.err().unwrap().to_string());
    let start = words(&[4, 6, 0, 2, 77, 0]);
    let mut readers = vec![0; 184];
    readers[..128].fill(b'x');
    let readers = [words(&[1]), readers].concat();
    // Up to the name of the reader
    let connected = |end: [u32; 5]| [vec![0; 132], words(&end)].concat();

    let eof = "failed to fill whole buffer";
    assert_eq!(error(&[]), eof);
    assert_eq!(
        error(&[&words(&[5, 0, 0x8010_001E])]),
        "pcscd says 0x8010001e"
    );
    // It wants 4.5, but not even that
    let refused = words(&[4, 5, 0x8010_001E]);
    assert_eq!(error(&[&refused, &refused]), "pcscd says 0x8010001e");
    assert_eq!(
        error(&[&start[..12], &words(&[2, 0, 0x8010_0002])]),
        "pcscd says 0x80100002"
    );
    assert_eq!(error(&[&start, &words(&[1025])]), "pcscd has 1025 readers");
    assert_eq!(
        error(&[&start, &words(&[u32::MAX])]),
        "pcscd has 4294967295 readers"
    );
    assert_eq!(error(&[&start, &readers[..100]]), eof);
    assert_eq!(
        error(&[&start, &readers, &connected([2, 3, 1, 1, 0x8010_0069])]),
        "pcscd says 0x80100069"
    );
    let what = "the card has the protocol 4";
    assert_eq!(
        error(&[&start, &readers, &connected([2, 3, 1, 4, 0])]),
        what
    );

    let with_card = |answers: &[&[u8]], f: &dyn Fn(SmartCardReader)| {
        let good = connected([2, 3, 1, 2, 0]);
        let all = [&start, &readers, &good, &answers.concat()[..]].concat();
        with_answers(&all, |r| f(r.unwrap()));
    };
    let sizes = |size, status| words(&[1, 2, 16, 1, 3, 16, size, status]);
    for answer in [
        &sizes(265, 0)[..],
        &sizes(u32::MAX, 0),
        &sizes(2, 0),
        &sizes(2, 1),
        &[1],
    ] {
        with_card(&[answer], &|mut c| assert_eq!(c.write(&[0]), None));
    }
    // libfido2 has 258 bytes for it.
    with_card(&[&sizes(264, 0), &[7; 264]], &|mut c| {
        c.write(&[0]).unwrap();
        assert_eq!(c.read(&mut [0; 258]), None);
    });
    with_card(&[&sizes(0, 0), &sizes(3, 0), &[7; 3]], &|mut c| {
        for size in [None, Some(3)] {
            c.write(&[0]).unwrap();
            assert_eq!(c.read(&mut [0; 258]), size);
        }
        assert_eq!(c.read(&mut [0; 258]), None);
    });

    // The end can come anywhere.
    let said = secret_of_a_card(6);
    for end in (0..said.len()).step_by(7) {
        with_answers(&said[..end], |card| {
            let device = card.ok().and_then(|c| Device::at_reader(Box::new(c)).ok());
            device.map(|mut d| d.pin_retries())
        });
    }
}

/// Answers whatever the input has: messages with their length before them, or reports.
struct Answers {
    input: std::vec::IntoIter<u8>,
    raw: bool,
    reports: std::collections::VecDeque<Vec<u8>>,
}

impl Transport for Answers {
    fn read(&mut self, report: &mut [u8]) -> Option<()> {
        report.copy_from_slice(&self.reports.pop_front()?);
        Some(())
    }

    fn write(&mut self, report: &[u8]) -> Option<()> {
        let (channel, content) = report[1..].split_at(4);
        let mut answer = Vec::new();
        if content[0] == 0x86 {
            answer.push(
                [
                    &[0x86, 0, 17],
                    &content[3..11],
                    &[1, 2, 3, 4, 2, 0, 0, 0, 4],
                ]
                .concat(),
            );
        } else if content[0] & 0x80 != 0 && self.raw {
            answer.extend((0..40).map(|_| self.input.by_ref().take(60).collect()));
        } else if content[0] & 0x80 != 0 {
            let size = self
                .input
                .by_ref()
                .take(2)
                .fold(0, |n, b| n << 8 | usize::from(b));
            let message: Vec<_> = self.input.by_ref().take(size % 5000).collect();
            let size = (message.len() as u16).to_be_bytes();
            let (first, rest) = message.split_at(message.len().min(57));
            answer.push([&[0x90, size[0], size[1]], first].concat());
            answer.extend(
                rest.chunks(59)
                    .enumerate()
                    .map(|(i, r)| [&[i as u8], r].concat()),
            );
        }
        for a in answer {
            let mut r = [channel, &a].concat();
            r.resize(REPORT_MAX, 0);
            self.reports.push_back(r);
        }
        Some(())
    }
}

/// The parts of answers at a reader, each with its length before it. The first one is what it has to be.
struct Parts(std::vec::IntoIter<u8>);

impl Card for Parts {
    fn write(&mut self, command: &[u8]) -> Option<()> {
        if command[1] == 0xa4 {
            let answer = [&[10], &b"FIDO_2_0"[..], &[0x90, 0], self.0.as_slice()].concat();
            self.0 = answer.into_iter();
        }
        Some(())
    }

    fn read(&mut self, answer: &mut [u8]) -> Option<usize> {
        let size = usize::from(self.0.next()?).min(answer.len());
        let part: Vec<_> = self.0.by_ref().take(size).collect();
        answer[..part.len()].copy_from_slice(&part);
        Some(part.len())
    }
}

/// The first byte says what we want, the rest is what the token answers.
fn ask_anything(data: &[u8]) {
    let Some((kind, answers)) = data.split_first() else {
        return;
    };
    if kind & 0x20 != 0 {
        with_answers(answers, |card| {
            let device = card.ok().and_then(|c| Device::at_reader(Box::new(c)).ok());
            if let Some(mut d) = device {
                let _ = d.pin_retries();
                let _ = d.make_credential(&credential(), Some("1234"));
            }
        });
        return;
    }
    let answers = Answers {
        input: answers.to_vec().into_iter(),
        raw: kind & 1 != 0,
        reports: [].into(),
    };
    let d = if kind & 0x10 != 0 {
        Device::at_reader(Box::new(Parts(answers.input)))
    } else {
        Device::at_port(Box::new(answers))
    };
    let Ok(mut d) = d else {
        return;
    };
    let pin = Some("1234").filter(|_| kind & 2 != 0);
    let c = credential();
    match kind >> 2 & 3 {
        0 => drop(d.pin_retries()),
        1 => drop(d.make_credential(&c, pin)),
        _ => {
            let mut a = Assertion::new(c.client_data_hash, c.rp_id, b"credential").unwrap();
            if kind & 4 != 0 {
                a.set_salt(&[1; 32]).unwrap();
            }
            drop(d.get_assertion(&a, pin));
        }
    }
}

/// What a good token answers, in that form
fn conversations() -> Vec<Vec<u8>> {
    let mut all = Vec::new();
    for (protocols, modern) in [(&[1][..], false), (&[2], true)] {
        for kind in [0, 4, 6, 8, 12, 14] {
            let a = Authenticator::new(&Settings::good(protocols, modern));
            let pin = Some("1234".to_owned()).filter(|_| kind & 2 != 0);
            let c = credential();
            let operation = match kind >> 2 {
                0 => Operation::Retries,
                1 => Operation::MakeCredential(MakeCredential {
                    rp_id: c.rp_id.into(),
                    rp_name: c.rp_name.into(),
                    user_id: c.user_id.into(),
                    user_name: c.user_name.into(),
                    user_display_name: None,
                    user_icon: None,
                    algorithm: c.algorithm,
                    hmac_secret: c.hmac_secret,
                    protection: c.protection,
                    rk: c.rk,
                    uv: c.uv,
                    pin,
                }),
                _ => Operation::GetAssertion(GetAssertion {
                    rp_id: c.rp_id.into(),
                    credential_id: b"\x02credential".to_vec(),
                    salt: Some(vec![1; 32]).filter(|_| kind & 4 != 0),
                    up: None,
                    uv: None,
                    pin,
                }),
            };
            let (a, _) = run(a, &[operation]);
            let (mut conversation, mut at_reader) = (vec![kind], vec![kind | 0x10]);
            for said in a.said {
                conversation.extend((said.len() as u16).to_be_bytes());
                conversation.extend(&said);
                let mut parts = said.chunks(253).peekable();
                while let Some(part) = parts.next() {
                    let status = if parts.peek().is_some() { 0x61 } else { 0x90 };
                    at_reader.push(part.len() as u8 + 2);
                    at_reader.extend(part.iter().chain(&[status, 0]));
                }
            }
            for c in [conversation, at_reader] {
                ask_anything(&c);
                all.push(c);
            }
        }
    }
    all.extend([4, 6].map(|minor| [&[0x20], &secret_of_a_card(minor)[..]].concat()));
    // The first with reports
    all.push([&[1, 0x90, 0, 1][..], &[0; 57]].concat());
    all
}

#[test]
#[ignore = "random input: docs/TESTING.md"]
fn fuzz_fido2() {
    sd_basic::log::fuzz_setup_logging();
    fuzz_harness::Target::without_corpus("fuzz-fido2")
        .seeds(conversations())
        .max_len(8192)
        .run(ask_anything);
}
