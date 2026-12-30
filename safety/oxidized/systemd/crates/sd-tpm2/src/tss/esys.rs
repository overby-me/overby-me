//! TPM 2.0 commands with sessions, names and parameter encryption (part 1 of the specification), as tss2-esys offers
//! them. Functions are called like those of the TSS without the prefix, and return codes are the same.

use std::cell::{Cell, Ref, RefCell};
use std::collections::HashMap;
use std::time::Duration;

use sd_basic::memory_util::Erased;
use sd_basic::random_util::random_bytes;

use super::constants::*;
use super::hash::{aes_cfb, digest_size, hash, hmac, kdfa, kdfe};
use super::mu::{
    Marshal, Reader, marshal_2b, marshal_secret_2b, put_2b, put_digest_list, put_u16, put_u32,
    unmarshal_2b,
};
use super::rc::Tss2Rc;
use super::tcti::Tcti;
use super::types::*;
use crate::crypto_util;

pub type Result<T> = std::result::Result<T, Tss2Rc>;

/// The sessions of a command. As many as the command has handles that need authorization come first.
pub type Sessions<'a> = [Option<&'a Tr>; 3];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
enum PolicySessionType {
    #[default]
    Plain,
    /// After PolicyAuthValue(): the HMAC has to prove knowledge of the authValue.
    AuthValue,
}

#[derive(Clone, Debug)]
struct Session {
    session_type: TPM2_SE,
    auth_hash: TPM2_ALG_ID,
    symmetric: TpmtSymDef,
    attributes: TPMA_SESSION,
    nonce_caller: Vec<u8>,
    nonce_tpm: Vec<u8>,
    session_key: Erased,
    policy: PolicySessionType,
    /// The name and authValue of the entity it is bound to
    bound_entity: Option<(Vec<u8>, Erased)>,
}

#[derive(Clone, Debug)]
enum Resource {
    WithoutMisc,
    Key(TpmtPublic),
    Nv(TpmsNvPublic),
    Session(Session),
}

/// An ESYS_TR: a handle of the TPM with everything needed to use it in commands.
#[derive(Clone, Debug)]
pub struct Tr {
    handle: TPM2_HANDLE,
    name: RefCell<Vec<u8>>,
    auth: RefCell<Erased>,
    rsrc: RefCell<Resource>,
}

/// The name of an object or NV index: the algorithm and the digest of its public area. `None` if we lack the algorithm.
pub fn calculate_name(name_alg: TPM2_ALG_ID, public: &impl Marshal) -> Option<Vec<u8>> {
    if name_alg == TPM2_ALG_NULL {
        return Some(Vec::new());
    }
    let mut name = name_alg.to_be_bytes().to_vec();
    name.extend(hash(name_alg, &[&public.to_bytes()])?);
    Some(name)
}

/// An authValue as the TPM keeps it: without zeros at the end, and the digest of one that is longer than that.
fn adapt_auth(auth: &[u8], name_alg: TPM2_ALG_ID) -> Erased {
    let strip = |auth: &[u8]| {
        let len = auth.iter().rposition(|b| *b != 0).map_or(0, |n| n + 1);
        auth[..len].to_vec()
    };
    let auth = Erased::from(strip(auth));
    match digest_size(name_alg) {
        Some(n) if auth.len() > n => hash(name_alg, &[&auth])
            .map_or(auth, |digest| Erased::from(strip(&Erased::from(digest)))),
        _ => auth,
    }
}

impl Tr {
    fn new(handle: TPM2_HANDLE, name: Vec<u8>, rsrc: Resource) -> Self {
        Self {
            handle,
            name: RefCell::new(name),
            auth: RefCell::default(),
            rsrc: RefCell::new(rsrc),
        }
    }

    /// An entity whose name is its handle: PCRs, sessions and the permanent handles.
    pub fn permanent(handle: TPM2_HANDLE) -> Self {
        Self::new(handle, handle.to_be_bytes().to_vec(), Resource::WithoutMisc)
    }

    /// The pseudo session that sends the authValue in the clear, ESYS_TR_PASSWORD.
    pub fn password() -> Self {
        Self::permanent(TPM2_RS_PW)
    }

    /// Esys_TR_GetTpmHandle()
    pub fn handle(&self) -> TPM2_HANDLE {
        self.handle
    }

    /// Esys_TR_GetName()
    pub fn name(&self) -> Vec<u8> {
        self.name.borrow().clone()
    }

    /// Esys_TR_SetAuth()
    pub fn set_auth(&self, auth: &[u8]) {
        let name_alg = match &*self.rsrc.borrow() {
            Resource::Key(p) => p.name_alg,
            Resource::Nv(p) => p.name_alg,
            Resource::WithoutMisc | Resource::Session(_) => TPM2_ALG_NULL,
        };
        *self.auth.borrow_mut() = adapt_auth(auth, name_alg);
    }

    fn session(&self) -> Option<Ref<'_, Session>> {
        Ref::filter_map(self.rsrc.borrow(), |r| {
            if let Resource::Session(s) = r {
                Some(s)
            } else {
                None
            }
        })
        .ok()
    }

    fn with_session<T>(&self, f: impl FnOnce(&mut Session) -> T) -> Option<T> {
        if let Resource::Session(s) = &mut *self.rsrc.borrow_mut() {
            Some(f(s))
        } else {
            None
        }
    }

    /// Esys_TRSess_GetAttributes()
    pub fn session_attributes(&self) -> Option<TPMA_SESSION> {
        self.session().map(|s| s.attributes)
    }

    /// Esys_TRSess_SetAttributes(): replaces the bits in `mask` by those in `flags`.
    pub fn set_session_attributes(&self, flags: TPMA_SESSION, mask: TPMA_SESSION) -> Result<()> {
        self.with_session(|s| s.attributes = (s.attributes & !mask) | (flags & mask))
            .ok_or(Tss2Rc::ESYS_BAD_TR)
    }

    /// Esys_TRSess_GetNonceTPM()
    pub fn session_nonce_tpm(&self) -> Option<Vec<u8>> {
        self.session().map(|s| s.nonce_tpm.clone())
    }

    fn key_public(&self) -> Result<TpmtPublic> {
        if let Resource::Key(p) = &*self.rsrc.borrow() {
            Ok(p.clone())
        } else {
            Err(Tss2Rc::ESYS_BAD_TR)
        }
    }

    /// Esys_TR_Serialize()
    pub fn serialize(&self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        put_u32(&mut out, self.handle);
        put_2b(&mut out, &self.name.borrow());
        match &*self.rsrc.borrow() {
            Resource::WithoutMisc => put_u32(&mut out, IESYSC_WITHOUT_MISC_RSRC),
            Resource::Key(p) => {
                put_u32(&mut out, IESYSC_KEY_RSRC);
                out.extend(marshal_2b(p));
            }
            Resource::Nv(p) => {
                put_u32(&mut out, IESYSC_NV_RSRC);
                out.extend(marshal_2b(p));
            }
            Resource::Session(_) => return Err(Tss2Rc::ESYS_NOT_IMPLEMENTED),
        }
        Ok(out)
    }

    fn unmarshal(r: &mut Reader<'_>) -> Result<Self> {
        let handle = r.u32()?;
        let name = r.tpm2b(TPM2B_NAME_MAX)?;
        let rsrc = match r.u32()? {
            IESYSC_WITHOUT_MISC_RSRC => Resource::WithoutMisc,
            IESYSC_KEY_RSRC => Resource::Key(unmarshal_2b(r)?),
            IESYSC_NV_RSRC => Resource::Nv(unmarshal_2b(r)?),
            _ => return Err(Tss2Rc::ESYS_NOT_IMPLEMENTED),
        };
        Ok(Self::new(handle, name, rsrc))
    }

    /// Esys_TR_Deserialize(). This does not talk to the TPM, so nothing says that the object exists.
    pub fn deserialize(data: &[u8]) -> Result<Self> {
        Self::unmarshal(&mut Reader::new(data))
    }

    /// The first write to an NV index sets an attribute, and changes the name with it.
    fn nv_written(&self) {
        if let Resource::Nv(p) = &mut *self.rsrc.borrow_mut()
            && p.attributes & TPMA_NV_WRITTEN == 0
        {
            p.attributes |= TPMA_NV_WRITTEN;
            if let Some(n) = calculate_name(p.name_alg, p) {
                *self.name.borrow_mut() = n;
            }
        }
    }
}

const IESYSC_WITHOUT_MISC_RSRC: u32 = 0;
const IESYSC_KEY_RSRC: u32 = 1;
const IESYSC_NV_RSRC: u32 = 2;

/// Both have a TPM2B as first parameter, which a session may encrypt
#[derive(Clone, Copy, Default)]
struct Crypt {
    command: bool,
    response: bool,
}

const NO_CRYPT: Crypt = Crypt {
    command: false,
    response: false,
};
const CRYPT_COMMAND: Crypt = Crypt {
    command: true,
    response: false,
};
const CRYPT_RESPONSE: Crypt = Crypt {
    command: false,
    response: true,
};
const CRYPT_BOTH: Crypt = Crypt {
    command: true,
    response: true,
};

struct Command<'a> {
    code: TPM2_CC,
    handles: &'a [&'a Tr],
    /// How many of the handles need authorization, always the first ones.
    n_auth: usize,
    sessions: Sessions<'a>,
    parameters: Vec<u8>,
    crypt: Crypt,
    /// Whether the response has a handle
    returns_handle: bool,
}

struct Response<'a> {
    handle: TPM2_HANDLE,
    parameters: Erased,
    /// That of the `Esys`
    unusable: &'a Cell<bool>,
}

impl Response<'_> {
    fn read<T>(&self, f: impl FnOnce(&mut Reader<'_>) -> Result<T>) -> Result<T> {
        let result = f(&mut Reader::new(&self.parameters));
        if result.is_err() {
            self.unusable.set(true);
        }
        result
    }
}

/// What is needed to check the response of one session.
struct SessionState {
    hmac_key: Erased,
    /// The key for parameter encryption
    session_value: Erased,
    encrypts: bool,
    /// Without a key there is nothing to calculate an HMAC with, and the TPM accepts none.
    skip_hmac: bool,
}

fn crypt_parameter(
    s: &Session,
    value: &[u8],
    newer: &[u8],
    older: &[u8],
    params: &mut [u8],
    encrypt: bool,
) -> Result<()> {
    let mut r = Reader::new(params);
    let size = usize::from(r.u16()?);
    if size == 0 {
        return Ok(());
    }
    r.bytes(size)?;
    if s.symmetric.algorithm != TPM2_ALG_AES || s.symmetric.mode != TPM2_ALG_CFB {
        return Err(Tss2Rc::ESYS_BAD_VALUE);
    }
    let bits = usize::from(s.symmetric.key_bits);
    let secret = Erased::from(
        kdfa(s.auth_hash, value, "CFB", newer, older, bits + 128)
            .ok_or(Tss2Rc::ESYS_NOT_IMPLEMENTED)?,
    );
    let (key, iv) = secret.split_at(bits / 8);
    let iv = iv.first_chunk().ok_or(Tss2Rc::ESYS_GENERAL_FAILURE)?;
    aes_cfb(key, iv, &mut params[2..2 + size], encrypt).ok_or(Tss2Rc::ESYS_BAD_VALUE)
}

pub struct Esys {
    tcti: RefCell<Box<dyn Tcti>>,
    /// After an answer that is not one of a TPM nothing else is sent, as with the TSS: whoever made it up gets to see no more.
    unusable: Cell<bool>,
    /// The names of persistent objects and NV indexes, once they are known
    names: RefCell<HashMap<TPM2_HANDLE, Tpm2bName>>,
}

/// How often a command is sent if the TPM is too busy for it.
const MAX_SUBMISSIONS: u32 = 5;

impl Esys {
    pub fn new(tcti: Box<dyn Tcti>) -> Self {
        Self {
            tcti: RefCell::new(tcti),
            unusable: Cell::new(false),
            names: RefCell::default(),
        }
    }

    fn transceive(&self, command: &[u8]) -> Result<Vec<u8>> {
        let mut n = 1;
        loop {
            let response = self.tcti.borrow_mut().transceive(command)?;
            let mut r = Reader::new(&response);
            // Errors have one of these as well.
            if ![TPM2_ST_NO_SESSIONS, TPM2_ST_SESSIONS].contains(&r.u16()?) {
                return Err(Tss2Rc::SYS_MALFORMED_RESPONSE);
            }
            if r.u32()? as usize != response.len() {
                return Err(Tss2Rc::TCTI_MALFORMED_RESPONSE);
            }
            match r.u32()? {
                0 => return Ok(response),
                TPM2_RC_RETRY | TPM2_RC_TESTING | TPM2_RC_YIELDED if n < MAX_SUBMISSIONS => {
                    std::thread::sleep(Duration::from_millis(5 << (n - 1)));
                    n += 1;
                }
                rc => return Err(Tss2Rc(rc)),
            }
        }
    }

    /// The name that `tr_from_tpm_public()` has to find from now on.
    pub fn remember_name(&self, tr: &Tr) {
        self.names.borrow_mut().insert(tr.handle, tr.name());
    }

    fn execute(&self, mut c: Command<'_>) -> Result<Response<'_>> {
        // There may be secrets in it, and not every session encrypts.
        let mut parameters = Erased::from(std::mem::take(&mut c.parameters));
        if self.unusable.get() {
            return Err(Tss2Rc::ESYS_BAD_SEQUENCE);
        }
        let sessions: Vec<&Tr> = c.sessions.iter().flatten().copied().collect();
        if c.sessions[..c.n_auth].iter().any(Option::is_none) {
            return Err(Tss2Rc::ESYS_BAD_VALUE);
        }

        let mut states = Vec::new();
        let mut decrypt_nonce: Option<(usize, Vec<u8>)> = None;
        let mut encrypt_nonce: Option<(usize, Vec<u8>)> = None;
        for (i, tr) in sessions.iter().enumerate() {
            let state = tr.with_session(|s| -> Result<SessionState> {
                s.nonce_caller =
                    vec![0; digest_size(s.auth_hash).ok_or(Tss2Rc::ESYS_NOT_IMPLEMENTED)?];
                random_bytes(&mut s.nonce_caller);
                if s.attributes & TPMA_SESSION_DECRYPT != 0
                    && c.crypt.command
                    && decrypt_nonce.replace((i, s.nonce_tpm.clone())).is_some()
                {
                    return Err(Tss2Rc::ESYS_MULTIPLE_DECRYPT_SESSIONS);
                }
                let encrypts = s.attributes & TPMA_SESSION_ENCRYPT != 0 && c.crypt.response;
                if encrypts && encrypt_nonce.replace((i, s.nonce_tpm.clone())).is_some() {
                    return Err(Tss2Rc::ESYS_MULTIPLE_ENCRYPT_SESSIONS);
                }

                let mut session_value = s.session_key.clone();
                let mut hmac_key = s.session_key.clone();
                if i < c.n_auth {
                    let (auth, name) = (c.handles[i].auth.borrow(), c.handles[i].name.borrow());
                    session_value = join(&session_value, &auth);
                    let bound = s
                        .bound_entity
                        .as_ref()
                        .is_some_and(|(n, a)| *n == *name && **a == **auth);
                    let proves_auth = s.session_type != TPM2_SE_POLICY
                        || s.policy == PolicySessionType::AuthValue;
                    if !bound && proves_auth {
                        hmac_key = join(&hmac_key, &auth);
                    }
                }
                let skip_hmac = s.session_type == TPM2_SE_POLICY
                    && s.policy != PolicySessionType::AuthValue
                    && hmac_key.is_empty();
                Ok(SessionState {
                    hmac_key,
                    session_value,
                    encrypts,
                    skip_hmac,
                })
            });
            states.push(state.transpose()?);
        }

        if let Some((i, _)) = &decrypt_nonce
            && let (Some(s), Some(state)) = (sessions[*i].session(), &states[*i])
        {
            crypt_parameter(
                &s,
                &state.session_value,
                &s.nonce_caller,
                &s.nonce_tpm,
                &mut parameters,
                true,
            )?;
        }
        // If one session does both, its nonce is included once.
        if decrypt_nonce.as_ref().map(|(i, _)| i) == encrypt_nonce.as_ref().map(|(i, _)| i) {
            decrypt_nonce = None;
        }

        let command_nonces = |i: usize| -> Vec<u8> {
            let other = |n: &Option<(usize, Vec<u8>)>| match n {
                Some((k, nonce)) if *k > 0 && i == 0 => nonce.clone(),
                _ => Vec::new(),
            };
            let mut v = other(&decrypt_nonce);
            v.extend(other(&encrypt_nonce));
            v
        };

        let mut auths = Vec::with_capacity(TPM2_MAX_COMMAND_SIZE);
        for (i, tr) in sessions.iter().enumerate() {
            put_u32(&mut auths, tr.handle);
            let (Some(s), Some(state)) = (tr.session(), &states[i]) else {
                put_2b(&mut auths, &[]);
                auths.push(0);
                match c.handles.get(i).filter(|_| i < c.n_auth) {
                    Some(h) => put_2b(&mut auths, &h.auth.borrow()),
                    None => put_2b(&mut auths, &[]),
                }
                continue;
            };
            let attributes = Self::effective_attributes(&s, c.crypt);
            put_2b(&mut auths, &s.nonce_caller);
            auths.push(attributes);
            if state.skip_hmac {
                put_2b(&mut auths, &[]);
                continue;
            }
            let names: Vec<Vec<u8>> = c.handles.iter().map(|h| h.name()).collect();
            let code = c.code.to_be_bytes();
            let mut parts: Vec<&[u8]> = vec![&code];
            parts.extend(names.iter().map(Vec::as_slice));
            parts.push(&parameters);
            let cp_hash = hash(s.auth_hash, &parts).ok_or(Tss2Rc::ESYS_NOT_IMPLEMENTED)?;
            let h = hmac(
                s.auth_hash,
                &state.hmac_key,
                &[
                    &cp_hash,
                    &s.nonce_caller,
                    &s.nonce_tpm,
                    &command_nonces(i),
                    &[attributes],
                ],
            )
            .ok_or(Tss2Rc::ESYS_NOT_IMPLEMENTED)?;
            put_2b(&mut auths, &h);
        }

        let auths = Erased::from(auths);
        let mut size = 10 + 4 * c.handles.len() + parameters.len();
        if !sessions.is_empty() {
            size += 4 + auths.len();
        }
        let mut command = Vec::with_capacity(size);
        put_u16(
            &mut command,
            if sessions.is_empty() {
                TPM2_ST_NO_SESSIONS
            } else {
                TPM2_ST_SESSIONS
            },
        );
        put_u32(&mut command, size as u32);
        put_u32(&mut command, c.code);
        for h in c.handles {
            put_u32(&mut command, h.handle);
        }
        if !sessions.is_empty() {
            put_u32(&mut command, auths.len() as u32);
            command.extend_from_slice(&auths);
        }
        command.extend_from_slice(&parameters);
        let command = Erased::from(command);

        let response = self
            .transceive(&command)
            .map(Erased::from)
            .and_then(|response| self.parse_response(&c, &sessions, &states, &response));
        if response.as_ref().is_err_and(|rc| !rc.is_answer()) {
            self.unusable.set(true);
        }
        response
    }

    fn effective_attributes(s: &Session, crypt: Crypt) -> TPMA_SESSION {
        let mut a = s.attributes;
        if !crypt.command {
            a &= !TPMA_SESSION_DECRYPT;
        }
        if !crypt.response {
            a &= !TPMA_SESSION_ENCRYPT;
        }
        a
    }

    fn parse_response(
        &self,
        c: &Command<'_>,
        sessions: &[&Tr],
        states: &[Option<SessionState>],
        response: &[u8],
    ) -> Result<Response<'_>> {
        let mut r = Reader::new(response);
        let tag = r.u16()?;
        r.bytes(8)?;
        let handle = if c.returns_handle { r.u32()? } else { 0 };
        let expected_tag = if sessions.is_empty() {
            TPM2_ST_NO_SESSIONS
        } else {
            TPM2_ST_SESSIONS
        };
        if tag != expected_tag {
            return Err(Tss2Rc::ESYS_MALFORMED_RESPONSE);
        }
        if sessions.is_empty() {
            return Ok(Response {
                handle,
                parameters: Erased::from(r.remaining().to_vec()),
                unusable: &self.unusable,
            });
        }
        let size = r.u32()? as usize;
        let mut parameters = Erased::from(r.bytes(size)?.to_vec());
        for (tr, state) in sessions.iter().zip(states) {
            let nonce = r.tpm2b(TPM2B_NONCE_MAX)?;
            let attributes = r.u8()?;
            let received = r.tpm2b(TPM2B_DIGEST_MAX)?;
            let Some(state) = state else { continue };
            tr.with_session(|s| {
                s.nonce_tpm = nonce;
                if state.skip_hmac {
                    return Ok(());
                }
                let rp_hash = hash(s.auth_hash, &[&[0; 4], &c.code.to_be_bytes(), &parameters]);
                let expected = rp_hash.and_then(|h| {
                    hmac(
                        s.auth_hash,
                        &state.hmac_key,
                        &[&h, &s.nonce_tpm, &s.nonce_caller, &[attributes]],
                    )
                });
                match expected {
                    None => Err(Tss2Rc::ESYS_NOT_IMPLEMENTED),
                    Some(e) if equal_constant_time(&e, &received) => Ok(()),
                    Some(_) => Err(Tss2Rc::ESYS_RSP_AUTH_FAILED),
                }
            })
            .unwrap_or(Ok(()))?;
        }
        for (tr, state) in sessions.iter().zip(states) {
            if let (Some(s), Some(state)) = (tr.session(), state)
                && state.encrypts
            {
                let (newer, older) = (s.nonce_tpm.clone(), s.nonce_caller.clone());
                crypt_parameter(
                    &s,
                    &state.session_value,
                    &newer,
                    &older,
                    &mut parameters,
                    false,
                )?;
            }
        }
        Ok(Response {
            handle,
            parameters,
            unusable: &self.unusable,
        })
    }

    pub fn startup(&self, startup_type: TPM2_SU) -> Result<()> {
        let parameters = startup_type.to_be_bytes().to_vec();
        self.simple(TPM2_CC_Startup, &[], 0, [None; 3], parameters, NO_CRYPT)
            .map(drop)
    }

    fn simple(
        &self,
        code: TPM2_CC,
        handles: &[&Tr],
        n_auth: usize,
        sessions: Sessions<'_>,
        parameters: Vec<u8>,
        crypt: Crypt,
    ) -> Result<Response<'_>> {
        self.execute(Command {
            code,
            handles,
            n_auth,
            sessions,
            parameters,
            crypt,
            returns_handle: false,
        })
    }

    /// The flag tells whether there is more.
    pub fn get_capability(
        &self,
        capability: TPM2_CAP,
        property: u32,
        property_count: u32,
    ) -> Result<(bool, TpmuCapabilities)> {
        let mut p = Vec::new();
        put_u32(&mut p, capability);
        put_u32(&mut p, property);
        put_u32(&mut p, property_count);
        let response = self.simple(TPM2_CC_GetCapability, &[], 0, [None; 3], p, NO_CRYPT)?;
        response.read(|r| Ok((r.u8()? != 0, r.get()?)))
    }

    pub fn get_random(&self, sessions: Sessions<'_>, bytes_requested: u16) -> Result<Vec<u8>> {
        let p = bytes_requested.to_be_bytes().to_vec();
        self.simple(TPM2_CC_GetRandom, &[], 0, sessions, p, CRYPT_RESPONSE)?
            .read(|r| r.tpm2b(TPM2B_DIGEST_MAX))
    }

    pub fn test_parms(&self, parms: &TpmuPublicParms) -> Result<()> {
        let mut p = Vec::new();
        put_u16(&mut p, parms.alg());
        parms.marshal(&mut p);
        self.simple(TPM2_CC_TestParms, &[], 0, [None; 3], p, NO_CRYPT)
            .map(drop)
    }

    /// A random secret and what the holder of the private part of `key` can calculate it from.
    fn salt(key: &TpmtPublic) -> Result<(Erased, Vec<u8>)> {
        let failed = |_| Tss2Rc::ESYS_GENERAL_FAILURE;
        let size = digest_size(key.name_alg).ok_or(Tss2Rc::ESYS_NOT_IMPLEMENTED)?;
        match (&key.parameters, &key.unique) {
            (TpmuPublicParms::Ecc { curve_id, .. }, TpmuPublicId::Ecc(point)) => {
                let (ephemeral, z) =
                    crypto_util::ecc_ecdh_ephemeral(*curve_id, point).map_err(failed)?;
                let salt = kdfe(key.name_alg, &z, "SECRET", &ephemeral.x, &point.x, size * 8);
                Ok((
                    Erased::from(salt.ok_or(Tss2Rc::ESYS_NOT_IMPLEMENTED)?),
                    ephemeral.to_bytes(),
                ))
            }
            (TpmuPublicParms::Rsa { exponent, .. }, TpmuPublicId::Rsa(n)) => {
                let mut salt = Erased::from(vec![0; size]);
                random_bytes(&mut salt);
                let e = if *exponent == 0 { 65537 } else { *exponent };
                let encrypted =
                    crypto_util::rsa_oaep_encrypt(n, e, key.name_alg, b"SECRET\0", &salt)
                        .map_err(failed)?;
                Ok((salt, encrypted))
            }
            _ => Err(Tss2Rc::ESYS_BAD_VALUE),
        }
    }

    /// The session has the attributes `continueSession` and no other, as with the TSS.
    pub fn start_auth_session(
        &self,
        tpm_key: Option<&Tr>,
        bind: Option<&Tr>,
        sessions: Sessions<'_>,
        session_type: TPM2_SE,
        symmetric: TpmtSymDef,
        auth_hash: TPM2_ALG_ID,
    ) -> Result<Tr> {
        let null = Tr::permanent(TPM2_RH_NULL);
        let size = digest_size(auth_hash).ok_or(Tss2Rc::ESYS_NOT_IMPLEMENTED)?;
        let mut nonce_caller = vec![0; size];
        random_bytes(&mut nonce_caller);
        let (salt, encrypted_salt) = match tpm_key {
            Some(k) => Self::salt(&k.key_public()?)?,
            None => Default::default(),
        };
        let mut p = Vec::new();
        put_2b(&mut p, &nonce_caller);
        put_2b(&mut p, &encrypted_salt);
        p.push(session_type);
        symmetric.marshal(&mut p);
        put_u16(&mut p, auth_hash);
        let response = self.execute(Command {
            code: TPM2_CC_StartAuthSession,
            handles: &[tpm_key.unwrap_or(&null), bind.unwrap_or(&null)],
            n_auth: 0,
            sessions,
            parameters: p,
            crypt: CRYPT_BOTH,
            returns_handle: true,
        })?;
        let nonce_tpm = response.read(|r| r.tpm2b(TPM2B_NONCE_MAX))?;

        // TPM2_RH_NULL is the same as nothing, and has no part in the key.
        let bind = bind.filter(|b| b.handle != TPM2_RH_NULL);
        let bound_entity = bind.map(|b| (b.name(), b.auth.borrow().clone()));
        let mut session_key = Erased::default();
        if tpm_key.is_some() || bind.is_some() {
            let auth = bound_entity
                .as_ref()
                .map(|(_, a)| a.clone())
                .unwrap_or_default();
            let secret = join(&auth, &salt);
            let key = kdfa(
                auth_hash,
                &secret,
                "ATH",
                &nonce_tpm,
                &nonce_caller,
                size * 8,
            );
            session_key = Erased::from(key.ok_or(Tss2Rc::ESYS_NOT_IMPLEMENTED)?);
        }
        let session = Session {
            session_type,
            auth_hash,
            symmetric,
            attributes: TPMA_SESSION_CONTINUESESSION,
            nonce_caller,
            nonce_tpm,
            session_key,
            policy: PolicySessionType::Plain,
            bound_entity,
        };
        Ok(Tr {
            rsrc: RefCell::new(Resource::Session(session)),
            ..Tr::permanent(response.handle)
        })
    }

    pub fn flush_context(&self, handle: &Tr) -> Result<()> {
        // The handle is a parameter here, not part of the handle area.
        let p = handle.handle.to_be_bytes().to_vec();
        self.simple(TPM2_CC_FlushContext, &[], 0, [None; 3], p, NO_CRYPT)
            .map(drop)
    }

    /// An object that a response returned, after checking that the name belongs to its public area.
    fn object(handle: TPM2_HANDLE, name: Vec<u8>, public: TpmtPublic) -> Result<Tr> {
        if calculate_name(public.name_alg, &public).is_some_and(|n| n != name) {
            return Err(Tss2Rc::ESYS_MALFORMED_RESPONSE);
        }
        Ok(Tr::new(handle, name, Resource::Key(public)))
    }

    /// `public` is a template.
    pub fn create_primary(
        &self,
        primary_handle: &Tr,
        sessions: Sessions<'_>,
        sensitive: &TpmsSensitiveCreate,
        public: &TpmtPublic,
    ) -> Result<(Tr, TpmtPublic)> {
        let response = self.execute(Command {
            code: TPM2_CC_CreatePrimary,
            handles: &[primary_handle],
            n_auth: 1,
            sessions,
            parameters: Self::create_parameters(sensitive, public),
            crypt: CRYPT_BOTH,
            returns_handle: true,
        })?;
        let (tr, public) = response.read(|r| {
            let public: TpmtPublic = unmarshal_2b(r)?;
            Self::skip_creation(r)?;
            let name = r.tpm2b(TPM2B_NAME_MAX)?;
            Ok((Self::object(response.handle, name, public.clone())?, public))
        })?;
        tr.set_auth(&sensitive.user_auth);
        Ok((tr, public))
    }

    fn create_parameters(sensitive: &TpmsSensitiveCreate, public: &TpmtPublic) -> Vec<u8> {
        let sensitive = TpmsSensitiveCreate {
            user_auth: adapt_auth(&sensitive.user_auth, public.name_alg),
            data: sensitive.data.clone(),
        };
        let mut p = marshal_secret_2b(&sensitive);
        p.extend(marshal_2b(public));
        put_2b(&mut p, &[]);
        put_u32(&mut p, 0);
        p
    }

    /// The creation data, its hash and the ticket, which nobody uses.
    fn skip_creation(r: &mut Reader<'_>) -> Result<()> {
        r.tpm2b(usize::MAX)?;
        r.tpm2b(TPM2B_DIGEST_MAX)?;
        r.get::<TpmtTicket>().map(drop)
    }

    pub fn create(
        &self,
        parent: &Tr,
        sessions: Sessions<'_>,
        sensitive: &TpmsSensitiveCreate,
        public: &TpmtPublic,
    ) -> Result<(Tpm2bPrivate, TpmtPublic)> {
        let p = Self::create_parameters(sensitive, public);
        let response = self.simple(TPM2_CC_Create, &[parent], 1, sessions, p, CRYPT_BOTH)?;
        response.read(|r| Ok((r.tpm2b(TPM2B_PRIVATE_MAX)?, unmarshal_2b(r)?)))
    }

    pub fn load(
        &self,
        parent: &Tr,
        sessions: Sessions<'_>,
        private: &[u8],
        public: &TpmtPublic,
    ) -> Result<Tr> {
        let mut p = Vec::new();
        put_2b(&mut p, private);
        p.extend(marshal_2b(public));
        let response = self.execute(Command {
            code: TPM2_CC_Load,
            handles: &[parent],
            n_auth: 1,
            sessions,
            parameters: p,
            crypt: CRYPT_BOTH,
            returns_handle: true,
        })?;
        response.read(|r| {
            let name = r.tpm2b(TPM2B_NAME_MAX)?;
            Self::object(response.handle, name, public.clone())
        })
    }

    pub fn load_external(
        &self,
        sessions: Sessions<'_>,
        private: Option<&TpmtSensitive>,
        public: &TpmtPublic,
        hierarchy: TPM2_HANDLE,
    ) -> Result<Tr> {
        let mut p = private.map_or_else(|| vec![0, 0], marshal_secret_2b);
        p.extend(marshal_2b(public));
        put_u32(&mut p, hierarchy);
        let response = self.execute(Command {
            code: TPM2_CC_LoadExternal,
            handles: &[],
            n_auth: 0,
            sessions,
            parameters: p,
            crypt: CRYPT_BOTH,
            returns_handle: true,
        })?;
        response.read(|r| {
            let name = r.tpm2b(TPM2B_NAME_MAX)?;
            Self::object(response.handle, name, public.clone())
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the parameters of the TPM command, as in the specification"
    )]
    pub fn import(
        &self,
        parent: &Tr,
        sessions: Sessions<'_>,
        encryption_key: &[u8],
        object_public: &TpmtPublic,
        duplicate: &[u8],
        in_sym_seed: &[u8],
        symmetric_alg: &TpmtSymDef,
    ) -> Result<Tpm2bPrivate> {
        let mut p = Vec::new();
        put_2b(&mut p, encryption_key);
        p.extend(marshal_2b(object_public));
        put_2b(&mut p, duplicate);
        put_2b(&mut p, in_sym_seed);
        symmetric_alg.marshal(&mut p);
        self.simple(TPM2_CC_Import, &[parent], 1, sessions, p, CRYPT_BOTH)?
            .read(|r| r.tpm2b(TPM2B_PRIVATE_MAX))
    }

    /// The public area, the name and the qualified name.
    pub fn read_public(
        &self,
        object: &Tr,
        sessions: Sessions<'_>,
    ) -> Result<(TpmtPublic, Tpm2bName, Tpm2bName)> {
        let response = self.simple(
            TPM2_CC_ReadPublic,
            &[object],
            0,
            sessions,
            Vec::new(),
            CRYPT_RESPONSE,
        )?;
        response.read(|r| {
            Ok((
                unmarshal_2b(r)?,
                r.tpm2b(TPM2B_NAME_MAX)?,
                r.tpm2b(TPM2B_NAME_MAX)?,
            ))
        })
    }

    pub fn nv_read_public(
        &self,
        index: &Tr,
        sessions: Sessions<'_>,
    ) -> Result<(TpmsNvPublic, Tpm2bName)> {
        let response = self.simple(
            TPM2_CC_NV_ReadPublic,
            &[index],
            0,
            sessions,
            Vec::new(),
            CRYPT_RESPONSE,
        )?;
        response.read(|r| Ok((unmarshal_2b(r)?, r.tpm2b(TPM2B_NAME_MAX)?)))
    }

    /// Esys_TR_FromTPMPublic(). The name is part of what a session authenticates, but not known at first, so with a
    /// session the public area is read twice. `ESYS_GENERAL_FAILURE` if the name is not the one that is known already.
    pub fn tr_from_tpm_public(&self, handle: TPM2_HANDLE, sessions: Sessions<'_>) -> Result<Tr> {
        let read = |tr: &Tr, sessions: Sessions<'_>| -> Result<Tr> {
            let tr = if handle & TPM2_HR_RANGE_MASK == TPM2_HR_NV_INDEX {
                let (public, name) = self.nv_read_public(tr, sessions)?;
                if calculate_name(public.name_alg, &public).is_some_and(|n| n != name) {
                    return Err(Tss2Rc::ESYS_MALFORMED_RESPONSE);
                }
                Tr::new(handle, name, Resource::Nv(public))
            } else {
                let (public, name, _) = self.read_public(tr, sessions)?;
                Self::object(handle, name, public)?
            };
            let known = self.names.borrow().get(&handle).cloned();
            if known.is_some_and(|name| name != tr.name()) {
                return Err(Tss2Rc::ESYS_GENERAL_FAILURE);
            }
            // The kernel uses the handles of transient objects again and again.
            if handle & TPM2_HR_RANGE_MASK != TPM2_HR_TRANSIENT {
                self.remember_name(&tr);
            }
            Ok(tr)
        };
        if matches!(
            (handle >> 24) as u8,
            TPM2_HT_LOADED_SESSION | TPM2_HT_SAVED_SESSION | TPM2_HT_PCR | TPM2_HT_PERMANENT
        ) {
            return Ok(Tr::permanent(handle));
        }
        let tr = read(&Tr::permanent(handle), [None; 3])?;
        if sessions.iter().all(Option::is_none) {
            Ok(tr)
        } else {
            read(&tr, sessions)
        }
    }

    /// The context has what the TSS adds to it: what is known about the object besides what the TPM encrypted.
    pub fn context_save(&self, object: &Tr) -> Result<TpmsContext> {
        let response = self.simple(
            TPM2_CC_ContextSave,
            &[object],
            0,
            [None; 3],
            Vec::new(),
            NO_CRYPT,
        )?;
        let mut context: TpmsContext = response.read(|r| r.get())?;
        let mut blob = vec![0; 4];
        put_2b(&mut blob, &context.context_blob);
        put_u16(&mut blob, 0);
        blob.extend(object.serialize()?);
        context.context_blob = blob;
        Ok(context)
    }

    pub fn context_load(&self, context: &TpmsContext) -> Result<Tr> {
        let mut r = Reader::new(&context.context_blob);
        r.u32()?;
        let context_blob = r.tpm2b(TPM2_MAX_CONTEXT_SIZE)?;
        r.u16()?;
        let mut tr = Tr::unmarshal(&mut r)?;
        tr.handle = self
            .execute(Command {
                code: TPM2_CC_ContextLoad,
                handles: &[],
                n_auth: 0,
                sessions: [None; 3],
                parameters: TpmsContext {
                    context_blob,
                    ..context.clone()
                }
                .to_bytes(),
                crypt: NO_CRYPT,
                returns_handle: true,
            })?
            .handle;
        Ok(tr)
    }

    /// Makes a transient object persistent, or removes a persistent one if the handle is its own.
    pub fn evict_control(
        &self,
        auth: &Tr,
        object: &Tr,
        sessions: Sessions<'_>,
        persistent_handle: TPM2_HANDLE,
    ) -> Result<Tr> {
        let p = persistent_handle.to_be_bytes().to_vec();
        self.simple(
            TPM2_CC_EvictControl,
            &[auth, object],
            1,
            sessions,
            p,
            NO_CRYPT,
        )?;
        let persistent = Tr {
            handle: persistent_handle,
            ..object.clone()
        };
        if object.handle == persistent_handle {
            self.names.borrow_mut().remove(&persistent_handle);
        } else {
            self.remember_name(&persistent);
        }
        Ok(persistent)
    }

    pub fn pcr_read(
        &self,
        selection: &TpmlPcrSelection,
    ) -> Result<(u32, TpmlPcrSelection, Vec<Tpm2bDigest>)> {
        let response = self.simple(
            TPM2_CC_PCR_Read,
            &[],
            0,
            [None; 3],
            selection.to_bytes(),
            NO_CRYPT,
        )?;
        response.read(|r| {
            Ok((
                r.u32()?,
                r.get()?,
                r.tpml(TPML_DIGEST_MAX, |r| r.tpm2b(TPM2B_DIGEST_MAX))?,
            ))
        })
    }

    pub fn pcr_extend(&self, pcr: u32, sessions: Sessions<'_>, digests: &[TpmtHa]) -> Result<()> {
        let mut p = Vec::new();
        put_u32(&mut p, digests.len() as u32);
        digests.iter().for_each(|d| d.marshal(&mut p));
        self.simple(
            TPM2_CC_PCR_Extend,
            &[&Tr::permanent(pcr)],
            1,
            sessions,
            p,
            NO_CRYPT,
        )
        .map(drop)
    }

    pub fn policy_auth_value(&self, session: &Tr, sessions: Sessions<'_>) -> Result<()> {
        self.simple(
            TPM2_CC_PolicyAuthValue,
            &[session],
            0,
            sessions,
            Vec::new(),
            NO_CRYPT,
        )?;
        session
            .with_session(|s| s.policy = PolicySessionType::AuthValue)
            .ok_or(Tss2Rc::ESYS_BAD_TR)
    }

    pub fn policy_nv_written(
        &self,
        session: &Tr,
        sessions: Sessions<'_>,
        written_set: bool,
    ) -> Result<()> {
        let p = vec![u8::from(written_set)];
        self.simple(
            TPM2_CC_PolicyNvWritten,
            &[session],
            0,
            sessions,
            p,
            NO_CRYPT,
        )
        .map(drop)
    }

    pub fn policy_authorize_nv(
        &self,
        auth: &Tr,
        nv_index: &Tr,
        policy_session: &Tr,
        sessions: Sessions<'_>,
    ) -> Result<()> {
        let handles = [auth, nv_index, policy_session];
        self.simple(
            TPM2_CC_PolicyAuthorizeNV,
            &handles,
            1,
            sessions,
            Vec::new(),
            NO_CRYPT,
        )
        .map(drop)
    }

    pub fn policy_pcr(
        &self,
        session: &Tr,
        sessions: Sessions<'_>,
        pcr_digest: &[u8],
        selection: &TpmlPcrSelection,
    ) -> Result<()> {
        let mut p = Vec::new();
        put_2b(&mut p, pcr_digest);
        selection.marshal(&mut p);
        self.simple(TPM2_CC_PolicyPCR, &[session], 0, sessions, p, CRYPT_COMMAND)
            .map(drop)
    }

    pub fn policy_or(
        &self,
        session: &Tr,
        sessions: Sessions<'_>,
        branches: &[Tpm2bDigest],
    ) -> Result<()> {
        let mut p = Vec::new();
        put_digest_list(&mut p, branches);
        self.simple(TPM2_CC_PolicyOR, &[session], 0, sessions, p, NO_CRYPT)
            .map(drop)
    }

    pub fn policy_get_digest(&self, session: &Tr, sessions: Sessions<'_>) -> Result<Tpm2bDigest> {
        let response = self.simple(
            TPM2_CC_PolicyGetDigest,
            &[session],
            0,
            sessions,
            Vec::new(),
            CRYPT_RESPONSE,
        )?;
        response.read(|r| r.tpm2b(TPM2B_DIGEST_MAX))
    }

    pub fn policy_authorize(
        &self,
        session: &Tr,
        sessions: Sessions<'_>,
        approved_policy: &[u8],
        policy_ref: &[u8],
        key_sign: &[u8],
        check_ticket: &TpmtTicket,
    ) -> Result<()> {
        let mut p = Vec::new();
        put_2b(&mut p, approved_policy);
        put_2b(&mut p, policy_ref);
        put_2b(&mut p, key_sign);
        check_ticket.marshal(&mut p);
        self.simple(
            TPM2_CC_PolicyAuthorize,
            &[session],
            0,
            sessions,
            p,
            CRYPT_COMMAND,
        )
        .map(drop)
    }

    fn policy_auth_parameters(
        nonce_tpm: &[u8],
        cp_hash_a: &[u8],
        policy_ref: &[u8],
        expiration: i32,
    ) -> Vec<u8> {
        let mut p = Vec::new();
        put_2b(&mut p, nonce_tpm);
        put_2b(&mut p, cp_hash_a);
        put_2b(&mut p, policy_ref);
        p.extend(expiration.to_be_bytes());
        p
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the parameters of the TPM command, as in the specification"
    )]
    pub fn policy_signed(
        &self,
        auth_object: &Tr,
        policy_session: &Tr,
        sessions: Sessions<'_>,
        nonce_tpm: &[u8],
        cp_hash_a: &[u8],
        policy_ref: &[u8],
        expiration: i32,
        auth: &TpmtSignature,
    ) -> Result<()> {
        let mut p = Self::policy_auth_parameters(nonce_tpm, cp_hash_a, policy_ref, expiration);
        auth.marshal(&mut p);
        let handles = [auth_object, policy_session];
        self.simple(TPM2_CC_PolicySigned, &handles, 0, sessions, p, CRYPT_BOTH)
            .map(drop)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the parameters of the TPM command, as in the specification"
    )]
    pub fn policy_secret(
        &self,
        auth: &Tr,
        policy_session: &Tr,
        sessions: Sessions<'_>,
        nonce_tpm: &[u8],
        cp_hash_a: &[u8],
        policy_ref: &[u8],
        expiration: i32,
    ) -> Result<()> {
        let p = Self::policy_auth_parameters(nonce_tpm, cp_hash_a, policy_ref, expiration);
        self.simple(
            TPM2_CC_PolicySecret,
            &[auth, policy_session],
            1,
            sessions,
            p,
            CRYPT_BOTH,
        )
        .map(drop)
    }

    pub fn verify_signature(
        &self,
        key: &Tr,
        sessions: Sessions<'_>,
        digest: &[u8],
        signature: &TpmtSignature,
    ) -> Result<TpmtTicket> {
        let mut p = Vec::new();
        put_2b(&mut p, digest);
        signature.marshal(&mut p);
        self.simple(
            TPM2_CC_VerifySignature,
            &[key],
            0,
            sessions,
            p,
            CRYPT_COMMAND,
        )?
        .read(|r| r.get())
    }

    pub fn unseal(&self, item: &Tr, sessions: Sessions<'_>) -> Result<Erased> {
        let response = self.simple(
            TPM2_CC_Unseal,
            &[item],
            1,
            sessions,
            Vec::new(),
            CRYPT_RESPONSE,
        )?;
        response.read(|r| r.tpm2b(TPM2B_SENSITIVE_DATA_MAX).map(Erased::from))
    }

    pub fn nv_define_space(
        &self,
        auth_handle: &Tr,
        sessions: Sessions<'_>,
        auth: &[u8],
        public: &TpmsNvPublic,
    ) -> Result<Tr> {
        let mut p = Vec::new();
        put_2b(&mut p, &adapt_auth(auth, public.name_alg));
        p.extend(marshal_2b(public));
        self.simple(
            TPM2_CC_NV_DefineSpace,
            &[auth_handle],
            1,
            sessions,
            p,
            CRYPT_COMMAND,
        )?;
        let name = calculate_name(public.name_alg, public).ok_or(Tss2Rc::ESYS_NOT_IMPLEMENTED)?;
        let tr = Tr::new(public.nv_index, name, Resource::Nv(public.clone()));
        tr.set_auth(auth);
        self.remember_name(&tr);
        Ok(tr)
    }

    pub fn nv_undefine_space(
        &self,
        auth_handle: &Tr,
        index: &Tr,
        sessions: Sessions<'_>,
    ) -> Result<()> {
        let handles = [auth_handle, index];
        self.simple(
            TPM2_CC_NV_UndefineSpace,
            &handles,
            1,
            sessions,
            Vec::new(),
            NO_CRYPT,
        )?;
        self.names.borrow_mut().remove(&index.handle);
        Ok(())
    }

    pub fn nv_write(
        &self,
        auth_handle: &Tr,
        index: &Tr,
        sessions: Sessions<'_>,
        data: &[u8],
        offset: u16,
    ) -> Result<()> {
        let mut p = Vec::new();
        put_2b(&mut p, data);
        put_u16(&mut p, offset);
        self.simple(
            TPM2_CC_NV_Write,
            &[auth_handle, index],
            1,
            sessions,
            p,
            CRYPT_COMMAND,
        )?;
        index.nv_written();
        self.remember_name(index);
        Ok(())
    }

    pub fn nv_extend(
        &self,
        auth_handle: &Tr,
        index: &Tr,
        sessions: Sessions<'_>,
        data: &[u8],
    ) -> Result<()> {
        let mut p = Vec::new();
        put_2b(&mut p, data);
        self.simple(
            TPM2_CC_NV_Extend,
            &[auth_handle, index],
            1,
            sessions,
            p,
            CRYPT_COMMAND,
        )?;
        index.nv_written();
        self.remember_name(index);
        Ok(())
    }

    pub fn nv_read(
        &self,
        auth_handle: &Tr,
        index: &Tr,
        sessions: Sessions<'_>,
        size: u16,
        offset: u16,
    ) -> Result<Vec<u8>> {
        let mut p = Vec::new();
        put_u16(&mut p, size);
        put_u16(&mut p, offset);
        let response = self.simple(
            TPM2_CC_NV_Read,
            &[auth_handle, index],
            1,
            sessions,
            p,
            CRYPT_RESPONSE,
        )?;
        response.read(|r| r.tpm2b(TPM2B_MAX_NV_BUFFER_MAX))
    }

    /// The bytes of a TPMS_ATTEST, which are what is signed, and the signature.
    fn attestation(response: &Response<'_>) -> Result<(Vec<u8>, TpmtSignature)> {
        response.read(|r| Ok((r.tpm2b(usize::MAX)?, r.get()?)))
    }

    /// `sign_handle` of `None` is the null hierarchy: nothing gets signed.
    pub fn quote(
        &self,
        sign_handle: &Tr,
        sessions: Sessions<'_>,
        qualifying_data: &[u8],
        scheme: &TpmtScheme,
        selection: &TpmlPcrSelection,
    ) -> Result<(Vec<u8>, TpmtSignature)> {
        let mut p = Vec::new();
        put_2b(&mut p, qualifying_data);
        scheme.marshal(&mut p);
        selection.marshal(&mut p);
        Self::attestation(&self.simple(
            TPM2_CC_Quote,
            &[sign_handle],
            1,
            sessions,
            p,
            CRYPT_BOTH,
        )?)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the parameters of the TPM command, as in the specification"
    )]
    pub fn nv_certify(
        &self,
        sign_handle: &Tr,
        auth_handle: &Tr,
        index: &Tr,
        sessions: Sessions<'_>,
        qualifying_data: &[u8],
        scheme: &TpmtScheme,
        size: u16,
        offset: u16,
    ) -> Result<(Vec<u8>, TpmtSignature)> {
        let mut p = Vec::new();
        put_2b(&mut p, qualifying_data);
        scheme.marshal(&mut p);
        put_u16(&mut p, size);
        put_u16(&mut p, offset);
        let handles = [sign_handle, auth_handle, index];
        Self::attestation(&self.simple(TPM2_CC_NV_Certify, &handles, 2, sessions, p, CRYPT_BOTH)?)
    }

    pub fn get_session_audit_digest(
        &self,
        privacy_admin_handle: &Tr,
        sign_handle: &Tr,
        session: &Tr,
        sessions: Sessions<'_>,
        qualifying_data: &[u8],
        scheme: &TpmtScheme,
    ) -> Result<(Vec<u8>, TpmtSignature)> {
        let mut p = Vec::new();
        put_2b(&mut p, qualifying_data);
        scheme.marshal(&mut p);
        let handles = [privacy_admin_handle, sign_handle, session];
        Self::attestation(&self.simple(
            TPM2_CC_GetSessionAuditDigest,
            &handles,
            2,
            sessions,
            p,
            CRYPT_BOTH,
        )?)
    }
}

/// Both one after the other, without leaving a copy behind.
fn join(a: &[u8], b: &[u8]) -> Erased {
    Erased::from([a, b].concat())
}

fn equal_constant_time(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
#[path = "../tests/esys.rs"]
mod tests;
