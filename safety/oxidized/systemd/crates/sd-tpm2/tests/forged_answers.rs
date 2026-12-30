//! Somebody sits between the programs and the TPM, and changes one answer. Ours and upstream's, which use tpm2-tss,
//! then have to come to the same end, for each answer and each change. What either sends must not have a secret in it.
//!
//! `$SWTPM` is the program for the TPM, `$PRISTINE` upstream's package. Changes of a single bit at random places are
//! made as well, `$ROUNDS` for each program and scenario, from `$SEED` on. `$FORGED_ANSWERS_LOG` is a file for the end
//! of every run. With `$FORGED_ANSWERS_EVERY` only a part of the changes is made, 20 for each twentieth.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::io::{ErrorKind, Read, Write};
use std::ops::Range;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sd_basic::hexdecoct::{base64mem, hexmem, unbase64mem};
use sd_basic::json::{ParseFlags, parse};
use sd_basic::sha256::sha256_direct;
use sd_tpm2::tpm2_util::{
    Tpm2UnsealParameters, tpm2_context_new, tpm2_create_primary, tpm2_get_srk_template,
    tpm2_marshal_public, tpm2_unseal, tpm2_util_pbkdf2_hmac_sha256,
};
use sd_tpm2::tss::esys::calculate_name;
use sd_tpm2::tss::{TPM2_ALG_ECC, TpmuPublicId};

const ST_NO_SESSIONS: [u8; 2] = [0x80, 1];
const ST_SESSIONS: [u8; 2] = [0x80, 2];
const ENCRYPT: u8 = 0x40;
const RC_FAILURE: u32 = 0x101;
const RC_RETRY: u32 = 0x922;

/// The commands of the programs: the code, the name, how many handles are in front of the sessions, and whether the
/// answer has one.
const COMMANDS: &[(u32, &str, usize, bool)] = &[
    (0x120, "EvictControl", 2, false),
    (0x131, "CreatePrimary", 1, true),
    (0x139, "DictionaryAttackLockReset", 1, false),
    (0x144, "Startup", 0, false),
    (0x14e, "NV_Read", 2, false),
    (0x153, "Create", 1, false),
    (0x156, "Import", 1, false),
    (0x157, "Load", 1, true),
    (0x15e, "Unseal", 1, false),
    (0x165, "FlushContext", 0, false),
    (0x167, "LoadExternal", 0, true),
    (0x169, "NV_ReadPublic", 1, false),
    (0x16a, "PolicyAuthorize", 1, false),
    (0x16b, "PolicyAuthValue", 1, false),
    (0x173, "ReadPublic", 1, false),
    (0x176, "StartAuthSession", 2, true),
    (0x177, "VerifySignature", 1, false),
    (0x17a, "GetCapability", 0, false),
    (0x17b, "GetRandom", 0, false),
    (0x17e, "PCR_Read", 0, false),
    (0x17f, "PolicyPCR", 1, false),
    (0x189, "PolicyGetDigest", 1, false),
    (0x18a, "TestParms", 0, false),
];

fn be16(b: &[u8], at: usize) -> usize {
    u16::from_be_bytes(b[at..at + 2].try_into().unwrap()).into()
}

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().unwrap())
}

fn command_info(command: &[u8]) -> (&'static str, usize, bool) {
    let code = be32(command, 6);
    let c = COMMANDS.iter().find(|c| c.0 == code);
    let (_, name, handles, returns) = c.unwrap_or_else(|| panic!("a new command: {code:#x}"));
    (name, *handles, *returns)
}

/// The contents of a TPM2B, and what is behind it
fn sized(b: &[u8], at: usize) -> Range<usize> {
    at + 2..at + 2 + be16(b, at)
}

#[derive(Clone)]
struct Session {
    nonce: Range<usize>,
    attributes: usize,
    hmac: Range<usize>,
}

/// Where things are in an answer. One that says no has nothing but a header.
struct Layout {
    handle: Option<Range<usize>>,
    parameters: Range<usize>,
    sessions: Vec<Session>,
}

impl Layout {
    fn new(answer: &[u8], returns_handle: bool) -> Self {
        if be32(answer, 6) != 0 {
            return Self {
                handle: None,
                parameters: answer.len()..answer.len(),
                sessions: Vec::new(),
            };
        }
        let mut at = 10;
        let handle = returns_handle.then(|| {
            at += 4;
            10..14
        });
        if answer[..2] != ST_SESSIONS {
            return Self {
                handle,
                parameters: at..answer.len(),
                sessions: Vec::new(),
            };
        }
        let parameters = at + 4..at + 4 + be32(answer, at) as usize;
        at = parameters.end;
        let mut sessions = Vec::new();
        while at < answer.len() {
            let nonce = sized(answer, at);
            let attributes = nonce.end;
            let hmac = sized(answer, attributes + 1);
            at = hmac.end;
            sessions.push(Session {
                nonce,
                attributes,
                hmac,
            });
        }
        Self {
            handle,
            parameters,
            sessions,
        }
    }

    /// The first parameter, if a session encrypts it
    fn encrypted(&self, answer: &[u8]) -> Option<Range<usize>> {
        self.sessions
            .iter()
            .any(|s| answer[s.attributes] & ENCRYPT != 0)
            .then(|| sized(answer, self.parameters.start))
    }
}

/// What a session of a command is: a password, or its attributes
fn command_sessions(command: &[u8]) -> Vec<String> {
    if command[..2] != ST_SESSIONS {
        return Vec::new();
    }
    let mut at = 10 + 4 * command_info(command).1;
    let end = at + 4 + be32(command, at) as usize;
    at += 4;
    let mut v = Vec::new();
    while at < end {
        let handle = be32(command, at);
        let nonce = sized(command, at + 4);
        let hmac = sized(command, nonce.end + 1);
        v.push(match handle >> 24 {
            0x40 => format!("password of {} bytes", hmac.len()),
            kind => format!(
                "session {kind:#x} attributes {:#x} HMAC of {} bytes",
                command[nonce.end],
                hmac.len()
            ),
        });
        at = hmac.end;
    }
    v
}

#[derive(Clone)]
struct Exchange {
    name: &'static str,
    /// Which one with that name it was, from 0 on
    n: usize,
    command: Vec<u8>,
    answer: Vec<u8>,
}

/// What a change knows: the answers so far, those of the last run that nobody disturbed, and a key that is as good as
/// the right one.
struct Known<'a> {
    before: &'a [Exchange],
    earlier: &'a [Exchange],
    other_public: &'a [u8],
    other_name: &'a [u8],
}

type Change = fn(&Exchange, &Layout, &Known<'_>) -> Option<Vec<u8>>;

fn with(b: &[u8], at: Range<usize>, new: &[u8]) -> Vec<u8> {
    [&b[..at.start], new, &b[at.end..]].concat()
}

/// The size in the header, after a change
fn fix_size(mut b: Vec<u8>) -> Vec<u8> {
    let size = u32::try_from(b.len()).unwrap();
    b[2..6].copy_from_slice(&size.to_be_bytes());
    b
}

fn flip(b: &[u8], at: usize, mask: u8) -> Option<Vec<u8>> {
    let mut b = b.to_vec();
    b[at] ^= mask;
    Some(b)
}

/// The nth session of an answer, and one that has something in the field if there is
fn nth<const N: usize>(l: &Layout) -> Option<&Session> {
    l.sessions.get(N)
}

fn hmac_bit<const N: usize>(e: &Exchange, l: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    let at = nth::<N>(l)?.hmac.clone().last()?;
    flip(&e.answer, at, 1)
}

fn hmac_empty<const N: usize>(e: &Exchange, l: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    let h = nth::<N>(l)?.hmac.clone();
    (!h.is_empty()).then(|| fix_size(with(&e.answer, h.start - 2..h.end, &[0, 0])))
}

fn hmac_zero<const N: usize>(e: &Exchange, l: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    let h = nth::<N>(l)?.hmac.clone();
    (!h.is_empty()).then(|| with(&e.answer, h.clone(), &vec![0; h.len()]))
}

fn hmac_short<const N: usize>(e: &Exchange, l: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    let h = nth::<N>(l)?.hmac.clone();
    let last = h.clone().last()?;
    let mut b = with(&e.answer, last..h.end, &[]);
    b[h.start - 1] -= 1;
    Some(fix_size(b))
}

/// An HMAC where the TPM sent none
fn hmac_added<const N: usize>(e: &Exchange, l: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    let h = nth::<N>(l)?.hmac.clone();
    let new = [&[0, 32][..], &[7; 32]].concat();
    h.is_empty()
        .then(|| fix_size(with(&e.answer, h.start - 2..h.end, &new)))
}

fn nonce_bit<const N: usize>(e: &Exchange, l: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    let at = nth::<N>(l)?.nonce.clone().last()?;
    flip(&e.answer, at, 1)
}

fn nonce_empty<const N: usize>(e: &Exchange, l: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    let n = nth::<N>(l)?.nonce.clone();
    (!n.is_empty()).then(|| fix_size(with(&e.answer, n.start - 2..n.end, &[0, 0])))
}

fn nonce_long<const N: usize>(e: &Exchange, l: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    let n = nth::<N>(l)?.nonce.clone();
    let new = [&[0, 65][..], &[7; 65]].concat();
    Some(fix_size(with(&e.answer, n.start - 2..n.end, &new)))
}

/// The nonce of the last answer with a session
fn nonce_old<const N: usize>(e: &Exchange, l: &Layout, k: &Known<'_>) -> Option<Vec<u8>> {
    let n = nth::<N>(l)?.nonce.clone();
    let old = k.before.iter().rev().find_map(|o| {
        let old = Layout::new(&o.answer, command_info(&o.command).2);
        let s = old.sessions.get(N)?;
        (s.nonce.len() == n.len() && !n.is_empty()).then(|| o.answer[s.nonce.clone()].to_vec())
    })?;
    Some(with(&e.answer, n, &old))
}

/// The last session says something else about encryption.
fn attributes_encrypt(e: &Exchange, l: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    flip(&e.answer, l.sessions.last()?.attributes, ENCRYPT)
}

fn attributes_continue<const N: usize>(e: &Exchange, l: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    flip(&e.answer, nth::<N>(l)?.attributes, 1)
}

fn attributes_audit<const N: usize>(e: &Exchange, l: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    flip(&e.answer, nth::<N>(l)?.attributes, 0x80)
}

fn encrypted_first_bit(e: &Exchange, l: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    let first = l.encrypted(&e.answer)?.next()?;
    flip(&e.answer, first, 0x80)
}

fn encrypted_last_bit(e: &Exchange, l: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    let last = l.encrypted(&e.answer)?.last()?;
    flip(&e.answer, last, 1)
}

/// The parameters that are not encrypted
fn plain(e: &Exchange, l: &Layout) -> Range<usize> {
    let start = l.encrypted(&e.answer).map_or(l.parameters.start, |r| r.end);
    start..l.parameters.end
}

fn plain_first_bit(e: &Exchange, l: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    let first = plain(e, l).next()?;
    flip(&e.answer, first, 1)
}

fn plain_middle_bit(e: &Exchange, l: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    let r = plain(e, l);
    let middle = r.clone().nth(r.len() / 2)?;
    flip(&e.answer, middle, 1)
}

fn plain_last_bit(e: &Exchange, l: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    let last = plain(e, l).last()?;
    flip(&e.answer, last, 1)
}

fn handle_next(e: &Exchange, l: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    flip(&e.answer, l.handle.clone()?.last()?, 1)
}

/// A handle that is always there: the hierarchy of the owner
fn handle_owner(e: &Exchange, l: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    Some(with(
        &e.answer,
        l.handle.clone()?,
        &0x4000_0001_u32.to_be_bytes(),
    ))
}

fn error(rc: u32) -> Vec<u8> {
    [
        &ST_NO_SESSIONS[..],
        &10_u32.to_be_bytes(),
        &rc.to_be_bytes(),
    ]
    .concat()
}

/// A tag that no TPM 2.0 has: that of TPM 1.2
fn other_tag(e: &Exchange, _: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    Some(with(&e.answer, 0..2, &[0, 0xc4]))
}

fn code_failure(_: &Exchange, _: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    Some(error(RC_FAILURE))
}

fn code_retry(_: &Exchange, _: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    Some(error(RC_RETRY))
}

fn code_failure_with_rest(e: &Exchange, _: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    Some(with(&e.answer, 6..10, &RC_FAILURE.to_be_bytes()))
}

/// A code of a layer of the TSS, which no TPM sends
fn code_of_a_layer(e: &Exchange, _: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    Some(with(&e.answer, 6..10, &0x0007_0000_u32.to_be_bytes()))
}

fn only_success(_: &Exchange, _: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    Some(error(0))
}

fn only_success_with_sessions(_: &Exchange, _: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    Some(with(&error(0), 0..2, &ST_SESSIONS))
}

fn size_more(e: &Exchange, _: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    let size = be32(&e.answer, 2) + 1;
    Some(with(&e.answer, 2..6, &size.to_be_bytes()))
}

fn size_less(e: &Exchange, _: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    let size = be32(&e.answer, 2) - 1;
    Some(with(&e.answer, 2..6, &size.to_be_bytes()))
}

fn size_huge(e: &Exchange, _: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    Some(with(&e.answer, 2..6, &[0xff; 4]))
}

fn size_zero(e: &Exchange, _: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    Some(with(&e.answer, 2..6, &[0; 4]))
}

fn cut_off(e: &Exchange, _: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    (e.answer.len() > 10).then(|| fix_size(e.answer[..e.answer.len() - 1].to_vec()))
}

fn byte_too_many(e: &Exchange, _: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    Some(fix_size([&e.answer[..], &[0]].concat()))
}

fn parameter_size(e: &Exchange, l: &Layout, by: i32) -> Option<Vec<u8>> {
    let at = l.parameters.start - 4;
    let size = be32(&e.answer, at).checked_add_signed(by)?;
    (!l.sessions.is_empty()).then(|| with(&e.answer, at..at + 4, &size.to_be_bytes()))
}

fn parameter_size_more(e: &Exchange, l: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    parameter_size(e, l, 1)
}

fn parameter_size_less(e: &Exchange, l: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    parameter_size(e, l, -1)
}

fn parameter_size_huge(e: &Exchange, l: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    parameter_size(e, l, i32::MAX)
}

/// The last answer to the same kind of command
fn replay_same(e: &Exchange, _: &Layout, k: &Known<'_>) -> Option<Vec<u8>> {
    let old = k.before.iter().rev().find(|o| o.name == e.name)?;
    (old.answer != e.answer).then(|| old.answer.clone())
}

fn replay_last(e: &Exchange, _: &Layout, k: &Known<'_>) -> Option<Vec<u8>> {
    let old = &k.before.last()?.answer;
    (*old != e.answer).then(|| old.clone())
}

/// The answer to this command when the program ran before
fn replay_run(e: &Exchange, _: &Layout, k: &Known<'_>) -> Option<Vec<u8>> {
    let same = |o: &&Exchange| o.name == e.name && o.n == e.n;
    let old = &k.earlier.iter().find(same)?.answer;
    (*old != e.answer).then(|| old.clone())
}

/// As if no session had been asked for
fn sessions_gone(e: &Exchange, l: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    let first = l.sessions.first()?;
    let mut b = e.answer[..first.nonce.start - 2].to_vec();
    b.drain(l.parameters.start - 4..l.parameters.start);
    Some(fix_size(with(&b, 0..2, &ST_NO_SESSIONS)))
}

fn sessions_not_there(e: &Exchange, l: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    let first = l.sessions.first()?;
    Some(fix_size(e.answer[..first.nonce.start - 2].to_vec()))
}

fn sessions_not_said(e: &Exchange, l: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    (!l.sessions.is_empty()).then(|| with(&e.answer, 0..2, &ST_NO_SESSIONS))
}

/// One session, empty, though the command had none
fn sessions_unasked(e: &Exchange, l: &Layout, _: &Known<'_>) -> Option<Vec<u8>> {
    if !l.sessions.is_empty() {
        return None;
    }
    let size = u32::try_from(l.parameters.len()).unwrap().to_be_bytes();
    let b = with(&e.answer, l.parameters.start..l.parameters.start, &size);
    Some(fix_size(with(
        &[&b[..], &[0, 0, 1, 0, 0]].concat(),
        0..2,
        &ST_SESSIONS,
    )))
}

/// Where the public part of a key and its name are
fn public_and_name(e: &Exchange, l: &Layout) -> Option<(Range<usize>, Range<usize>)> {
    if !["CreatePrimary", "ReadPublic"].contains(&e.name) {
        return None;
    }
    let public = sized(&e.answer, l.parameters.start);
    let name = match e.name {
        "ReadPublic" => sized(&e.answer, public.end),
        // The last of the parameters
        _ => l.parameters.end - 34..l.parameters.end,
    };
    Some((public, name))
}

fn other_public(e: &Exchange, l: &Layout, k: &Known<'_>) -> Option<Vec<u8>> {
    let (public, _) = public_and_name(e, l)?;
    Some(with(&e.answer, public, k.other_public))
}

fn other_name(e: &Exchange, l: &Layout, k: &Known<'_>) -> Option<Vec<u8>> {
    let name = if ["Load", "LoadExternal"].contains(&e.name) {
        sized(&e.answer, l.parameters.start)
    } else {
        public_and_name(e, l)?.1
    };
    Some(with(&e.answer, name, k.other_name))
}

/// Everything that a TPM would say about the other key
fn other_key(e: &Exchange, l: &Layout, k: &Known<'_>) -> Option<Vec<u8>> {
    let (public, name) = public_and_name(e, l)?;
    let b = with(&e.answer, public, k.other_public);
    Some(with(&b, name, k.other_name))
}

const CHANGES: &[(&str, Change)] = &[
    ("HMAC, a bit, session 1", hmac_bit::<0>),
    ("HMAC, a bit, session 2", hmac_bit::<1>),
    ("HMAC, empty, session 1", hmac_empty::<0>),
    ("HMAC, empty, session 2", hmac_empty::<1>),
    ("HMAC, zeros, session 1", hmac_zero::<0>),
    ("HMAC, zeros, session 2", hmac_zero::<1>),
    ("HMAC, a byte less, session 1", hmac_short::<0>),
    ("HMAC, a byte less, session 2", hmac_short::<1>),
    ("HMAC where there was none, session 1", hmac_added::<0>),
    ("HMAC where there was none, session 2", hmac_added::<1>),
    ("nonce, a bit, session 1", nonce_bit::<0>),
    ("nonce, a bit, session 2", nonce_bit::<1>),
    ("nonce, empty, session 1", nonce_empty::<0>),
    ("nonce, empty, session 2", nonce_empty::<1>),
    ("nonce, too long, session 1", nonce_long::<0>),
    ("nonce, too long, session 2", nonce_long::<1>),
    ("nonce of the last answer, session 1", nonce_old::<0>),
    ("nonce of the last answer, session 2", nonce_old::<1>),
    ("attribute encrypt, last session", attributes_encrypt),
    (
        "attribute continueSession, session 1",
        attributes_continue::<0>,
    ),
    (
        "attribute continueSession, session 2",
        attributes_continue::<1>,
    ),
    ("attribute audit, session 1", attributes_audit::<0>),
    ("attribute audit, session 2", attributes_audit::<1>),
    ("encrypted parameter, first bit", encrypted_first_bit),
    ("encrypted parameter, last bit", encrypted_last_bit),
    ("plain parameters, first byte", plain_first_bit),
    ("plain parameters, in the middle", plain_middle_bit),
    ("plain parameters, last byte", plain_last_bit),
    ("handle, the next one", handle_next),
    ("handle, that of the owner", handle_owner),
    ("tag, another one", other_tag),
    ("code, failure", code_failure),
    ("code, once more", code_retry),
    (
        "code, failure and the rest as it was",
        code_failure_with_rest,
    ),
    ("code of a layer of the TSS", code_of_a_layer),
    ("nothing but success", only_success),
    (
        "nothing but success, with sessions",
        only_success_with_sessions,
    ),
    ("size, one more", size_more),
    ("size, one less", size_less),
    ("size, 4 GB", size_huge),
    ("size, 0", size_zero),
    ("the last byte is missing", cut_off),
    ("a byte too many", byte_too_many),
    ("size of the parameters, one more", parameter_size_more),
    ("size of the parameters, one less", parameter_size_less),
    ("size of the parameters, 2 GB", parameter_size_huge),
    ("the answer to an earlier command like this", replay_same),
    ("the answer to the command before", replay_last),
    ("the answer when the program ran before", replay_run),
    ("sessions, none", sessions_gone),
    ("sessions, said but missing", sessions_not_there),
    ("sessions, there but not said", sessions_not_said),
    ("sessions, though there was none", sessions_unasked),
    ("public part of another key", other_public),
    ("name of another key", other_name),
    ("another key", other_key),
];

#[derive(Clone, Copy)]
enum What {
    Change(Change),
    /// Of the byte that is so many parts of 65536 into the answer, this bit
    Bit(usize, u8),
}

#[derive(Clone, Copy)]
struct Plan {
    name: &'static str,
    n: usize,
    what: What,
}

#[derive(Default)]
struct State {
    plan: Option<Plan>,
    /// After how many exchanges the change was made, and what the program got
    changed: Option<(usize, Vec<u8>)>,
    exchanges: Vec<Exchange>,
    earlier: Vec<Exchange>,
    other_public: Vec<u8>,
    other_name: Vec<u8>,
}

/// Between the programs and the TPM
struct Interposer {
    dir: PathBuf,
    state: Mutex<State>,
}

fn read_message(s: &mut UnixStream) -> Option<Vec<u8>> {
    let mut b = vec![0; 10];
    match s.read_exact(&mut b) {
        Err(e) if e.kind() == ErrorKind::UnexpectedEof => return None,
        r => r.unwrap(),
    }
    b.resize(be32(&b, 2) as usize, 0);
    s.read_exact(&mut b[10..]).unwrap();
    Some(b)
}

fn connect(path: &Path) -> UnixStream {
    // It has one client at a time, and a short queue.
    loop {
        match UnixStream::connect(path) {
            Ok(s) => return s,
            Err(e) if e.kind() == ErrorKind::WouldBlock => std::thread::yield_now(),
            Err(e) => panic!("{}: {e}", path.display()),
        }
    }
}

impl Interposer {
    fn new(dir: &Path) -> Arc<Self> {
        let i = Arc::new(Self {
            dir: dir.to_owned(),
            state: Mutex::default(),
        });
        for (name, control) in [("front", false), ("front.ctrl", true)] {
            let listener = UnixListener::bind(dir.join(name)).unwrap();
            let i = i.clone();
            std::thread::spawn(move || {
                for s in listener.incoming() {
                    let r = if control {
                        i.control(s.unwrap())
                    } else {
                        i.data(s.unwrap())
                    };
                    // The program may be gone in the middle of it.
                    drop(r);
                }
            });
        }
        i
    }

    fn control(&self, mut front: UnixStream) -> std::io::Result<()> {
        let mut back = connect(&self.dir.join("tpm.ctrl"));
        let mut b = [0; 4096];
        loop {
            let n = front.read(&mut b)?;
            if n == 0 {
                return Ok(());
            }
            back.write_all(&b[..n])?;
            let n = back.read(&mut b)?;
            front.write_all(&b[..n])?;
        }
    }

    fn data(&self, mut front: UnixStream) -> std::io::Result<()> {
        while let Some(command) = read_message(&mut front) {
            let (answer, forged) = self.exchange(command);
            front.write_all(&answer)?;
            if forged {
                // Who waits for more than there is notices it.
                return Ok(());
            }
        }
        Ok(())
    }

    fn direct(&self, command: &[u8]) -> Vec<u8> {
        let mut back = connect(&self.dir.join("tpm"));
        back.write_all(command).unwrap();
        read_message(&mut back).unwrap()
    }

    fn exchange(&self, command: Vec<u8>) -> (Vec<u8>, bool) {
        let mut state = self.state.lock().unwrap();
        let state = &mut *state;
        let (name, _, returns_handle) = command_info(&command);
        let n = state.exchanges.iter().filter(|e| e.name == name).count();
        let answer = self.direct(&command);
        let e = Exchange {
            name,
            n,
            command,
            answer,
        };
        let mut sent = (e.answer.clone(), false);
        if let Some(p) = state
            .plan
            .filter(|p| state.changed.is_none() && (p.name, p.n) == (name, n))
        {
            let known = Known {
                before: &state.exchanges,
                earlier: &state.earlier,
                other_public: &state.other_public,
                other_name: &state.other_name,
            };
            let new = match p.what {
                What::Change(f) => f(&e, &Layout::new(&e.answer, returns_handle), &known),
                What::Bit(at, mask) => flip(&e.answer, at * e.answer.len() / 65536, mask),
            };
            if let Some(new) = new {
                state.changed = Some((state.exchanges.len(), new.clone()));
                sent = (new, true);
            }
        }
        state.exchanges.push(e);
        sent
    }

    /// Nothing is left of the last run: a program that gave up may have left objects and sessions, and failures count.
    fn clean_up(&self) {
        const PASSWORD: [u8; 13] = [0, 0, 0, 9, 0x40, 0, 0, 9, 0, 0, 0, 0, 0];
        let command = |tag: [u8; 2], code: u32, rest: &[u8]| {
            let b = [&tag[..], &[0; 4], &code.to_be_bytes(), rest].concat();
            self.direct(&fix_size(b))
        };
        for kind in [0x80_u32, 2, 3] {
            let rest = [1, kind << 24, 254].map(u32::to_be_bytes).concat();
            let answer = command(ST_NO_SESSIONS, 0x17a, &rest);
            assert_eq!(be32(&answer, 6), 0, "TPM2_GetCapability()");
            for handle in answer[19..].chunks_exact(4) {
                let answer = command(ST_NO_SESSIONS, 0x165, handle);
                assert_eq!(be32(&answer, 6), 0, "TPM2_FlushContext()");
            }
        }
        let rest = [&0x4000_000a_u32.to_be_bytes()[..], &PASSWORD].concat();
        let answer = command(ST_SESSIONS, 0x139, &rest);
        assert_eq!(be32(&answer, 6), 0, "TPM2_DictionaryAttackLockReset()");
    }

    fn evict_srk(&self) {
        const PASSWORD: [u8; 13] = [0, 0, 0, 9, 0x40, 0, 0, 9, 0, 0, 0, 0, 0];
        let handles = [0x4000_0001_u32, 0x8100_0001]
            .map(u32::to_be_bytes)
            .concat();
        let rest = [&handles[..], &PASSWORD, &handles[4..]].concat();
        let b = [&ST_SESSIONS[..], &[0; 4], &0x120_u32.to_be_bytes(), &rest].concat();
        // It may not be there.
        self.direct(&fix_size(b));
    }

    /// From here on `plan` is what happens. Gives what happened since the last time.
    fn start(&self, plan: Option<Plan>) -> (Vec<Exchange>, Option<(usize, Vec<u8>)>) {
        let mut s = self.state.lock().unwrap();
        s.plan = plan;
        (std::mem::take(&mut s.exchanges), s.changed.take())
    }
}

struct Swtpm(Child);

impl Drop for Swtpm {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn swtpm(dir: &Path) -> Swtpm {
    let program = std::env::var_os("SWTPM").expect("$SWTPM is not set");
    let dir = dir.to_str().unwrap();
    let child = Command::new(program)
        .args(["socket", "--tpm2", "--flags", "not-need-init"])
        .args(["--tpmstate", &format!("dir={dir}")])
        .args(["--server", &format!("type=unixio,path={dir}/tpm")])
        .args(["--ctrl", &format!("type=unixio,path={dir}/tpm.ctrl")])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    while !Path::new(&format!("{dir}/tpm.ctrl")).exists() {
        std::thread::sleep(Duration::from_millis(5));
    }
    Swtpm(child)
}

/// How a run ended. What either sends after the change has to be the same as well, or less from ours.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum End {
    Refused,
    /// It did what it should have done without the change.
    Right,
    /// It says that it did.
    Wrong,
    Crashed,
    /// It takes the PIN for a wrong one, and asks for another.
    AsksAgain,
    Hangs,
}

/// Whether the process waits for somebody to type something in, whom an agent would ask
fn asks_for_a_password(pid: u32) -> bool {
    let questions = std::fs::read_dir("/run/systemd/ask-password");
    questions.into_iter().flatten().flatten().any(|q| {
        let text = std::fs::read_to_string(q.path()).unwrap_or_default();
        text.lines().any(|l| l == format!("PID={pid}"))
    })
}

struct Directory(PathBuf);

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn find(what: &str) -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let path = exe.ancestors().map(|d| d.join(what)).find(|p| p.exists());
    path.unwrap_or_else(|| panic!("{what} is not there, build it first"))
}

const TEXT: &[u8] = b"nobody has to know what is in here";
const PIN: &str = "4711-but-longer";
const PASSWORD: &str = "a password for the disk";

struct Test {
    dir: Directory,
    interposer: Arc<Interposer>,
    _swtpm: Swtpm,
    log: String,
}

/// What a scenario runs: the program, its arguments, and variables. `D` stands for the device, `O` for the directory.
struct Scenario {
    name: &'static str,
    program: &'static str,
    arguments: &'static [&'static str],
    /// The storage root key is not there before.
    without_srk: bool,
}

const SCENARIOS: &[Scenario] = &[
    Scenario {
        name: "encrypt",
        program: "systemd-creds",
        arguments: &[
            "encrypt",
            "--with-key=tpm2",
            "--tpm2-device=D",
            "--tpm2-pcrs=7",
            "--name=x",
            "O/text",
            "O/new",
        ],
        without_srk: false,
    },
    Scenario {
        name: "encrypt-first",
        program: "systemd-creds",
        arguments: &[
            "encrypt",
            "--with-key=tpm2",
            "--tpm2-device=D",
            "--tpm2-pcrs=7",
            "--name=x",
            "O/text",
            "O/new",
        ],
        without_srk: true,
    },
    Scenario {
        name: "decrypt",
        program: "systemd-creds",
        arguments: &["decrypt", "--tpm2-device=D", "--name=x", "O/cred", "O/new"],
        without_srk: false,
    },
    Scenario {
        name: "encrypt-signed",
        program: "systemd-creds",
        arguments: &[
            "encrypt",
            "--with-key=tpm2-with-public-key",
            "--tpm2-device=D",
            "--tpm2-public-key=O/public.pem",
            "--tpm2-public-key-pcrs=11",
            "--name=x",
            "O/text",
            "O/new",
        ],
        without_srk: false,
    },
    Scenario {
        name: "decrypt-signed",
        program: "systemd-creds",
        arguments: &[
            "decrypt",
            "--tpm2-device=D",
            "--tpm2-signature=O/signature",
            "--name=x",
            "O/cred-signed",
            "O/new",
        ],
        without_srk: false,
    },
    Scenario {
        name: "enroll-pin",
        program: "systemd-cryptenroll",
        arguments: &[
            "--tpm2-device=D",
            "--tpm2-pcrs=7",
            "--tpm2-with-pin=direct",
            "O/new",
        ],
        without_srk: false,
    },
    Scenario {
        name: "unlock-pin",
        program: "systemd-cryptenroll",
        arguments: &["--unlock-tpm2-device=D", "--recovery-key", "O/new"],
        without_srk: false,
    },
];

impl Test {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("forged-{name}-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let swtpm = swtpm(&dir);
        let interposer = Interposer::new(&dir);
        let t = Self {
            dir: Directory(dir),
            interposer,
            _swtpm: swtpm,
            log: String::new(),
        };
        std::fs::write(t.path("text"), TEXT).unwrap();
        t
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.0.join(name)
    }

    fn device(&self) -> String {
        format!("swtpm:path={}", self.path("front").display())
    }

    fn program(&self, name: &str, ours: bool) -> PathBuf {
        if ours {
            return find(name);
        }
        let p = PathBuf::from(std::env::var_os("PRISTINE").expect("$PRISTINE is not set"));
        let dirs = ["usr/bin", "usr/lib/systemd"].map(|d| p.join(d).join(name));
        dirs.into_iter().find(|p| p.exists()).unwrap()
    }

    fn command(&self, name: &str, ours: bool, arguments: &[&str]) -> Command {
        let mut c = Command::new(self.program(name, ours));
        for a in arguments {
            let a = a.replace("O/", &format!("{}/", self.dir.0.display()));
            c.arg(match a.strip_suffix("=D") {
                Some(option) => format!("{option}={}", self.device()),
                None => a,
            });
        }
        c.env("NEWPIN", PIN)
            .env("PIN", PIN)
            .env("PASSWORD", PASSWORD)
            .env("SYSTEMD_LOG_LEVEL", "debug")
            .env("SYSTEMD_LOG_TARGET", "console")
            .stdin(Stdio::null());
        c
    }

    fn succeed(&self, c: &mut Command) -> Vec<u8> {
        let output = c.output().unwrap();
        assert!(
            output.status.success(),
            "{c:?}: {}\n{}{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    /// Everything that the scenarios read, made by upstream's programs
    fn prepare(&self) {
        let dir = &self.dir.0;
        for (arguments, out) in [
            (
                vec![
                    "genpkey",
                    "-algorithm",
                    "RSA",
                    "-pkeyopt",
                    "rsa_keygen_bits:2048",
                ],
                "private.pem",
            ),
            (vec!["pkey", "-pubout", "-in", "private.pem"], "public.pem"),
        ] {
            let mut c = Command::new("openssl");
            self.succeed(c.args(arguments).args(["-out", out]).current_dir(dir));
        }
        // What systemd-measure writes, which only knows the TPM of the kernel: PCR 11 is still empty.
        let selection = [&1_u32.to_be_bytes()[..], &[0, 0xb, 3, 0, 1 << 3, 0]].concat();
        let policy = [
            &[0; 32][..],
            &0x17f_u32.to_be_bytes(),
            &selection,
            &sha256_direct([0; 32]),
        ];
        let policy = sha256_direct(policy.concat());
        std::fs::write(self.path("policy"), policy).unwrap();
        let mut c = Command::new("openssl");
        c.args(["dgst", "-sha256", "-sign", "private.pem", "policy"]);
        let signature = self.succeed(c.current_dir(dir));
        let mut c = Command::new("openssl");
        c.args([
            "rsa",
            "-pubin",
            "-in",
            "public.pem",
            "-RSAPublicKey_out",
            "-outform",
            "DER",
        ]);
        let fingerprint = sha256_direct(self.succeed(c.current_dir(dir)));
        let json = format!(
            r#"{{"sha256":[{{"pcrs":[11],"pkfp":"{}","pol":"{}","sig":"{}"}}]}}"#,
            hexmem(fingerprint),
            hexmem(policy),
            base64mem(signature)
        );
        std::fs::write(self.path("signature"), json).unwrap();
        for (scenario, to) in [("encrypt", "cred"), ("encrypt-signed", "cred-signed")] {
            let s = SCENARIOS.iter().find(|s| s.name == scenario).unwrap();
            self.succeed(&mut self.command(s.program, false, s.arguments));
            std::fs::rename(self.path("new"), self.path(to)).unwrap();
        }

        let file = std::fs::File::create(self.path("disk")).unwrap();
        file.set_len(20 << 20).unwrap();
        std::fs::write(self.path("password"), PASSWORD).unwrap();
        let mut c = Command::new("cryptsetup");
        c.args([
            "luksFormat",
            "--batch-mode",
            "--pbkdf",
            "pbkdf2",
            "--pbkdf-force-iterations",
            "1000",
        ])
        .args(["--luks2-keyslots-size", "1m", "disk", "password"])
        .current_dir(dir);
        self.succeed(&mut c);
        std::fs::copy(self.path("disk"), self.path("new")).unwrap();
        let s = SCENARIOS.iter().find(|s| s.name == "enroll-pin").unwrap();
        self.succeed(&mut self.command(s.program, false, s.arguments));
        std::fs::rename(self.path("new"), self.path("disk-pin")).unwrap();

        // A key like the storage root key
        let c = tpm2_context_new(Some(&self.device())).unwrap();
        let mut template = tpm2_get_srk_template(TPM2_ALG_ECC).unwrap();
        if let TpmuPublicId::Ecc(p) = &mut template.unique {
            p.x = vec![7; 32];
            p.y = vec![7; 32];
        }
        let (public, _) = tpm2_create_primary(&c, None, 0x4000_0001, &template, None).unwrap();
        let mut state = self.interposer.state.lock().unwrap();
        state.other_public = tpm2_marshal_public(&public)[2..].to_vec();
        state.other_name = calculate_name(public.name_alg, &public).unwrap();
        assert_eq!(state.other_name.len(), 34);
    }

    /// The file that the scenario writes, as it is before
    fn before(&self, s: &Scenario) {
        let new = self.path("new");
        let _ = std::fs::remove_file(&new);
        match s.name {
            "enroll-pin" => drop(std::fs::copy(self.path("disk"), new).unwrap()),
            "unlock-pin" => drop(std::fs::copy(self.path("disk-pin"), new).unwrap()),
            _ => {}
        }
    }

    /// Whether the scenario did what it should
    fn is_right(&self, s: &Scenario) -> bool {
        let signed = s.name.ends_with("signed");
        match s.name {
            "decrypt" | "decrypt-signed" => {
                std::fs::read(self.path("new")).is_ok_and(|b| b == TEXT)
            }
            "encrypt" | "encrypt-first" | "encrypt-signed" => {
                let mut arguments = vec!["decrypt", "--tpm2-device=D", "--name=x", "O/new", "-"];
                if signed {
                    arguments.insert(1, "--tpm2-signature=O/signature");
                }
                let output = self.command("systemd-creds", false, &arguments).output();
                output.unwrap().stdout == TEXT
            }
            "enroll-pin" => {
                let unlock = SCENARIOS.iter().find(|s| s.name == "unlock-pin").unwrap();
                let status = self
                    .command(unlock.program, false, unlock.arguments)
                    .output();
                status.unwrap().status.success()
            }
            // It has a slot more.
            "unlock-pin" => self.tokens("new").contains("systemd-recovery"),
            _ => unreachable!(),
        }
    }

    fn tokens(&self, disk: &str) -> String {
        let mut c = Command::new("cryptsetup");
        c.args(["luksDump", "--dump-json-metadata"])
            .arg(self.path(disk));
        String::from_utf8(self.succeed(&mut c)).unwrap()
    }

    fn run(
        &mut self,
        s: &Scenario,
        ours: bool,
        plan: Option<Plan>,
    ) -> (End, Vec<Exchange>, Option<(usize, Vec<u8>)>) {
        self.interposer.start(None);
        self.before(s);
        if s.without_srk {
            self.interposer.evict_srk();
        }
        self.interposer.clean_up();
        self.interposer.start(plan);
        let mut command = self.command(s.program, ours, s.arguments);
        let output = std::fs::File::create(self.path("output")).unwrap();
        let mut child = command
            .stdout(output.try_clone().unwrap())
            .stderr(output)
            .spawn()
            .unwrap();
        let since = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Ok(status);
            }
            let asks = asks_for_a_password(child.id());
            if asks || since.elapsed() > Duration::from_secs(60) {
                child.kill().unwrap();
                child.wait().unwrap();
                break Err(if asks { End::AsksAgain } else { End::Hangs });
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        let (exchanges, changed) = self.interposer.start(None);
        let end = match status {
            Err(end) => end,
            Ok(s) if s.signal().is_some() => End::Crashed,
            Ok(status) if !status.success() => End::Refused,
            Ok(_) => {
                self.interposer.clean_up();
                if self.is_right(s) {
                    End::Right
                } else {
                    End::Wrong
                }
            }
        };
        (end, exchanges, changed)
    }

    fn output(&self) -> String {
        String::from_utf8_lossy(&std::fs::read(self.path("output")).unwrap()).into_owned()
    }

    /// What nobody may see in the scenario: the text, the secret that the TPM keeps, the PIN and what is made of it.
    fn secrets(&self, s: &Scenario) -> Vec<Secret> {
        let mut secrets = vec![Secret::new("the text", TEXT)];
        let context = tpm2_context_new(Some(&self.device())).unwrap();
        if s.program == "systemd-creds" {
            let file = match s.name {
                "decrypt" => "cred",
                "decrypt-signed" => "cred-signed",
                _ => "new",
            };
            let c = unbase64mem(&std::fs::read_to_string(self.path(file)).unwrap()).unwrap();
            let u32_at = |at: usize| u32::from_le_bytes(c[at..at + 4].try_into().unwrap()) as usize;
            // struct encrypted_credential_header, then tpm2_credential_header, tpm2_public_key_credential_header if it is
            // signed, and tpm2_pinned_srk_credential_header
            let at = (32 + u32_at(24)).next_multiple_of(8);
            let blob = at + 20..at + 20 + u32_at(at + 12);
            let hash = blob.end..blob.end + u32_at(at + 16);
            let mut srk_at = hash.end.next_multiple_of(8);
            let mut public_key = Vec::new();
            let signature = std::fs::read_to_string(self.path("signature")).unwrap();
            let signature = parse(signature, ParseFlags::empty()).unwrap();
            if s.name.ends_with("signed") {
                assert_eq!(u32_at(srk_at), 1 << 11);
                srk_at = (srk_at + 12 + u32_at(srk_at + 8)).next_multiple_of(8);
                public_key = std::fs::read(self.path("public.pem")).unwrap();
            }
            let srk = srk_at + 4..srk_at + 4 + u32_at(srk_at);
            let p = Tpm2UnsealParameters {
                hash_pcr_mask: u32_at(at) as u32,
                pcr_bank: u16::from_le_bytes([c[at + 8], c[at + 9]]),
                primary_alg: u16::from_le_bytes([c[at + 10], c[at + 11]]),
                blobs: &[c[blob].to_vec()],
                known_policy_hash: &[c[hash].to_vec()],
                srk: &c[srk],
                pubkey: &public_key,
                pubkey_pcr_mask: if public_key.is_empty() { 0 } else { 1 << 11 },
                signature: Some(&signature),
                ..Default::default()
            };
            secrets.push(Secret::new(
                "the key of the credential",
                &tpm2_unseal(&context, &p).unwrap(),
            ));
        } else {
            let disk = if s.name == "enroll-pin" {
                "new"
            } else {
                "disk-pin"
            };
            let json = self.tokens(disk);
            let field = |name: &str| {
                let after = json.split_once(&format!("\"{name}\"")).unwrap().1;
                after.split('"').nth(1).unwrap().to_owned()
            };
            let hash = field("tpm2-policy-hash");
            let hash = (0..hash.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&hash[i..i + 2], 16).unwrap());
            let salted = tpm2_util_pbkdf2_hmac_sha256(
                PIN.as_bytes(),
                &unbase64mem(&field("tpm2_salt")).unwrap(),
            );
            let pin = base64mem(&*salted);
            let p = Tpm2UnsealParameters {
                hash_pcr_mask: 1 << 7,
                pcr_bank: 0xb,
                primary_alg: 0x23,
                blobs: &[unbase64mem(&field("tpm2-blob")).unwrap()],
                known_policy_hash: &[hash.collect()],
                srk: &unbase64mem(&field("tpm2_srk")).unwrap(),
                pin: Some(&pin),
                ..Default::default()
            };
            secrets.push(Secret::new(
                "the key of the disk",
                &tpm2_unseal(&context, &p).unwrap(),
            ));
            secrets.push(Secret::new("the PIN", PIN.as_bytes()));
            secrets.push(Secret::new("the salted PIN", &salted));
            secrets.push(Secret::new("the salted PIN, in base64", pin.as_bytes()));
            secrets.push(Secret::new(
                "the value for the TPM",
                &sha256_direct(pin.as_bytes()),
            ));
        }
        secrets
    }
}

/// The PCRs of a TPML_PCR_SELECTION, each with its bank
fn pcrs(b: &[u8], mut at: usize) -> Option<Vec<(usize, usize)>> {
    let mut pcrs = Vec::new();
    let count = be32(b.get(at..at + 4)?, 0);
    at += 4;
    for _ in 0..count {
        let bank = be16(b.get(at..at + 2)?, 0);
        let size = usize::from(*b.get(at + 2)?);
        let select = b.get(at + 3..at + 3 + size)?;
        pcrs.extend(
            (0..8 * size)
                .filter(|i| select[i / 8] >> (i % 8) & 1 != 0)
                .map(|i| (bank, i)),
        );
        at += 3 + size;
    }
    Some(pcrs)
}

/// Whether ours sends nothing that upstream's does not
fn sends_no_more(ours: &str, theirs: &str) -> bool {
    let mut theirs = theirs.split(' ');
    ours.is_empty() || ours.split(' ').all(|o| theirs.any(|t| t == o))
}

/// Ours does not take sessions that nobody asked for, no public area with the name of another one, and no answer with
/// other PCRs than those that it asked for.
fn only_ours_refuses(e: &Exchange, forged: &[u8]) -> bool {
    let unasked = e.command[..2] != ST_SESSIONS && forged[..2] == ST_SESSIONS;
    // Behind the header the public area and the name, each with its size
    let field = |at: usize| {
        let size = forged.get(at..at + 2)?;
        forged.get(at + 2..)?.get(..be16(size, 0))
    };
    let named_wrongly = || {
        let public = field(10)?;
        let name = [&[0, 0xb], &sha256_direct(public)[..]].concat();
        Some(field(12 + public.len())? != name)
    };
    let other_pcrs = || {
        let (asked, got) = (pcrs(&e.command, 10)?, pcrs(forged, 14)?);
        Some(!got.is_empty() && got.iter().all(|p| !asked.contains(p)))
    };
    unasked
        || e.name == "ReadPublic" && named_wrongly() == Some(true)
        || e.name == "PCR_Read" && other_pcrs() == Some(true)
}

/// Finds every piece of eight bytes.
struct Secret(&'static str, HashSet<Vec<u8>>);

impl Secret {
    fn new(what: &'static str, secret: &[u8]) -> Self {
        assert!(secret.len() >= 8, "{what}");
        Self(what, secret.windows(8).map(<[u8]>::to_vec).collect())
    }

    /// Where it is in what went to the TPM and came from there
    fn find(&self, exchanges: &[Exchange]) -> Option<String> {
        let is_in = |wire: &[u8]| wire.windows(8).any(|w| self.1.contains(w));
        let e = exchanges
            .iter()
            .find(|e| is_in(&e.command) || is_in(&e.answer))?;
        Some(format!("{} is in {}#{}", self.0, e.name, e.n))
    }
}

fn number(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |n| n.parse().unwrap())
}

fn run(name: &str) {
    sd_basic::log::log_setup();
    let mut t = Test::new(name);
    t.prepare();
    let s = SCENARIOS.iter().find(|s| s.name == name).unwrap();
    let programs = [("upstream", false), ("ours", true)];

    // Nobody disturbs them: the same commands, with the same protection, and no secret in them.
    let mut undisturbed = Vec::new();
    let mut constant_secrets = Vec::new();
    for (who, ours) in programs {
        let (end, exchanges, _) = t.run(s, ours, None);
        assert_eq!(end, End::Right, "{name}, {who}:\n{}", t.output());
        let secrets = t.secrets(s);
        for secret in &secrets {
            assert_eq!(secret.find(&exchanges), None, "{name}, {who}");
        }
        let shapes: Vec<_> = exchanges
            .iter()
            .map(|e| format!("{} {:?}", e.name, command_sessions(&e.command)))
            .collect();
        writeln!(
            t.log,
            "{name}, {who}, {} secrets, {} commands:\n  {}",
            secrets.len(),
            shapes.len(),
            shapes.join("\n  ")
        )
        .unwrap();
        undisturbed.push((exchanges, shapes));
        // Others are new each time.
        let makes_new_ones = s.name.starts_with("en");
        let is_constant = |s: &Secret| !makes_new_ones || ["the text", "the PIN"].contains(&s.0);
        constant_secrets = secrets.into_iter().filter(is_constant).collect();
    }

    let mut plans: Vec<(String, Plan)> = Vec::new();
    for e in &undisturbed[0].0 {
        plans.extend(CHANGES.iter().map(|(change, f)| {
            let plan = Plan {
                name: e.name,
                n: e.n,
                what: What::Change(*f),
            };
            ((*change).to_owned(), plan)
        }));
    }
    let mut seed = number("SEED", 1);
    let mut random = |n: usize| {
        // splitmix64
        seed = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = seed;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) as usize % n
    };
    for _ in 0..number("ROUNDS", 20) {
        let e = &undisturbed[0].0[random(undisturbed[0].0.len())];
        let what = What::Bit(random(65536), 1 << random(8));
        plans.push((
            "a random bit".to_owned(),
            Plan {
                name: e.name,
                n: e.n,
                what,
            },
        ));
    }

    // All of them take ten minutes and more.
    let every = number("FORGED_ANSWERS_EVERY", 1) as usize;
    let plans = plans
        .into_iter()
        .skip(number("SEED", 1) as usize % every)
        .step_by(every);

    let mut table: BTreeMap<String, BTreeMap<(End, End), usize>> = BTreeMap::new();
    let mut differences = Vec::new();
    for (change, plan) in plans {
        let mut ends = Vec::new();
        for ((who, ours), (earlier, _)) in programs.into_iter().zip(&undisturbed) {
            t.interposer
                .state
                .lock()
                .unwrap()
                .earlier
                .clone_from(earlier);
            let (end, exchanges, changed) = t.run(s, ours, Some(plan));
            let Some((at, forged)) = changed else {
                ends.push(None);
                continue;
            };
            for found in constant_secrets.iter().filter_map(|s| s.find(&exchanges)) {
                differences.push(format!(
                    "{}#{}: {change}: {who}: {found}",
                    plan.name, plan.n
                ));
            }
            let then: Vec<_> = exchanges[at + 1..].iter().map(|e| e.name).collect();
            let place = match plan.what {
                What::Bit(b, mask) => format!(
                    ", byte {} of {}, {mask:#x}",
                    b * exchanges[at].answer.len() / 65536,
                    exchanges[at].answer.len()
                ),
                What::Change(_) => String::new(),
            };
            writeln!(
                t.log,
                "{name}\t{}#{}\t{change}{place}\t{who}\t{end:?}\tthen {}",
                plan.name,
                plan.n,
                then.join(" ")
            )
            .unwrap();
            // What the TPM can do is no secret, and ours may ask once more.
            let then: Vec<_> = then.into_iter().filter(|n| *n != "GetCapability").collect();
            let stricter = only_ours_refuses(&exchanges[at], &forged);
            ends.push(Some((end, then.join(" "), stricter)));
        }
        let [theirs, ours] = &ends[..] else {
            unreachable!()
        };
        let place = format!("{}#{}: {change}", plan.name, plan.n);
        match (theirs, ours) {
            (None, None) => {}
            (Some((a, then_a, _)), Some((b, then_b, stricter))) => {
                *table
                    .entry(change)
                    .or_default()
                    .entry((*a, *b))
                    .or_default() += 1;
                // Upstream's has an assertion there, and ours goes on or not. It takes nothing that is wrong.
                let crashes = *a == End::Crashed && [End::Refused, End::Right].contains(b);
                let refuses = *b == End::Refused && *stricter;
                if a != b && !crashes && !refuses {
                    differences.push(format!("{place}: upstream {a:?}, ours {b:?}"));
                } else if a == b && !sends_no_more(then_b, then_a) {
                    differences.push(format!(
                        "{place}: upstream then sends {then_a}, ours {then_b}"
                    ));
                }
            }
            (a, b) => differences.push(format!("{place}: upstream {a:?}, ours {b:?}")),
        }
    }
    let mut text = format!("{name}: what changes, upstream and ours, how often\n");
    for (change, ends) in &table {
        writeln!(text, "  {change}: {ends:?}").unwrap();
    }
    writeln!(
        text,
        "{name}: {} differences\n  {}",
        differences.len(),
        differences.join("\n  ")
    )
    .unwrap();
    println!("{text}");
    if let Some(path) = std::env::var_os("FORGED_ANSWERS_LOG") {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
            .unwrap();
        f.write_all(format!("{}{text}", t.log).as_bytes()).unwrap();
    }
    assert_eq!(undisturbed[0].1, undisturbed[1].1, "{name}: the commands");
    assert!(
        differences.is_empty(),
        "{name}: {} differences",
        differences.len()
    );
}

#[test]
#[ignore = "needs $SWTPM, $PRISTINE, openssl and cryptsetup"]
fn encrypt() {
    run("encrypt");
}

#[test]
#[ignore = "needs $SWTPM, $PRISTINE, openssl and cryptsetup"]
fn encrypt_first() {
    run("encrypt-first");
}

#[test]
#[ignore = "needs $SWTPM, $PRISTINE, openssl and cryptsetup"]
fn decrypt() {
    run("decrypt");
}

#[test]
#[ignore = "needs $SWTPM, $PRISTINE, openssl and cryptsetup"]
fn encrypt_signed() {
    run("encrypt-signed");
}

#[test]
#[ignore = "needs $SWTPM, $PRISTINE, openssl and cryptsetup"]
fn decrypt_signed() {
    run("decrypt-signed");
}

#[test]
#[ignore = "needs $SWTPM, $PRISTINE, openssl and cryptsetup"]
fn enroll_pin() {
    run("enroll-pin");
}

#[test]
#[ignore = "needs $SWTPM, $PRISTINE, openssl and cryptsetup"]
fn unlock_pin() {
    run("unlock-pin");
}
